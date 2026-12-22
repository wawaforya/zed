use std::{ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use futures::{StreamExt as _, stream};
use gpui::{AppContext as _, AsyncApp, Context, Entity, Instant, Task};
use language::{
    Buffer, BufferSnapshot, SymbolKind,
    proto::{deserialize_version, serialize_version},
};
use rpc::{TypedEnvelope, proto};
use settings::Settings as _;
use text::{Anchor, Bias, BufferId, PointUtf16, ToOffset as _, ToPointUtf16 as _, Unclipped};
use util::ResultExt as _;

use super::{
    LanguageServerToQuery, LspStore,
    code_lens::{CodeLensActionId, CodeLensActions},
};
use crate::{
    CodeAction, DocumentSymbol, LspAction,
    lsp_command::{
        GetDocumentSymbols, GetImplementations, GetReferences, make_lsp_text_document_position,
    },
    project_settings::ProjectSettings,
};

const COUNT_CONCURRENCY: usize = 2;
const CACHE_LIFETIME: Duration = Duration::from_secs(15);
const MAX_CACHED_COUNTS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CodeLensTarget {
    References,
    Implementations,
    Locations,
}

pub fn navigation_target(command: &lsp::Command) -> Option<CodeLensTarget> {
    match command.command.as_str() {
        "roslyn.client.peekReferences"
        | "java.show.references"
        | "lua.showReferences"
        | "pyrefly.showReferences" => return Some(CodeLensTarget::References),
        "java.show.implementations" => return Some(CodeLensTarget::Implementations),
        _ => {}
    }

    // Both vtsls and rust-analyzer use the same command for references and implementations.
    let title = command.title.trim();
    let suffix = title.trim_start_matches(|character: char| character.is_ascii_digit());
    if suffix.len() != title.len() {
        let suffix = suffix.strip_prefix('+').unwrap_or(suffix).trim();
        match suffix.to_ascii_lowercase().as_str() {
            "reference" | "references" | "引用" | "个引用" | "处引用" => {
                return Some(CodeLensTarget::References);
            }
            "implementation" | "implementations" | "实现" | "个实现" | "处实现" => {
                return Some(CodeLensTarget::Implementations);
            }
            _ => {}
        }
    }

    match command.command.as_str() {
        "editor.action.showReferences"
        | "editor.action.goToLocations"
        | "editor.action.peekLocations"
        | "rust-analyzer.showReferences"
        | "cquery.showReferences" => Some(CodeLensTarget::Locations),
        _ => None,
    }
}

pub fn symbol_position(action: &CodeAction, snapshot: &BufferSnapshot) -> Anchor {
    let start = action.range.start;
    let LspAction::CodeLens(lens) = &action.lsp_action else {
        return start;
    };
    // rust-analyzer can place a lens above the whole item instead of the identifier.
    if let Some(argument) = lens
        .command
        .as_ref()
        .and_then(|command| command.arguments.as_ref())
        .and_then(|args| args.get(1))
        && let Ok(symbol) = serde_json::from_value::<lsp::Position>(argument.clone())
        && symbol > lens.range.start
        && symbol <= lens.range.end
    {
        let offset =
            language::point_from_lsp(symbol).0 - language::point_from_lsp(lens.range.start).0;
        let point = start.to_point_utf16(snapshot);
        if offset
            <= action
                .range
                .end
                .to_point_utf16(snapshot)
                .saturating_sub(point)
        {
            return snapshot
                .anchor_after(snapshot.clip_point_utf16(Unclipped(point + offset), Bias::Left));
        }
    }
    start
}

pub fn count_key(
    action: &CodeAction,
    snapshot: &BufferSnapshot,
) -> Option<(usize, CodeLensTarget)> {
    let command = action.lsp_action.command()?;
    if command.title.trim().is_empty() {
        return None;
    }
    let target = navigation_target(command)?;
    if target == CodeLensTarget::Locations {
        return None;
    }
    Some((
        symbol_position(action, snapshot).to_offset(snapshot),
        target,
    ))
}

#[derive(Debug, Default)]
pub(super) struct CountCache {
    symbols: Option<Arc<[Candidate]>>,
    values: HashMap<(usize, CodeLensTarget), (Instant, u32)>,
    epoch: u64,
}

#[derive(Clone, Debug)]
struct Candidate {
    range: Range<usize>,
    implementations: bool,
}

fn collect_candidates(
    symbols: &[DocumentSymbol],
    snapshot: &BufferSnapshot,
    out: &mut Vec<Candidate>,
) {
    use SymbolKind::{
        Class, Constructor, Enum, Function, Interface, Method, Object, Property, Struct,
        TypeParameter, Variable,
    };
    for symbol in symbols {
        collect_candidates(&symbol.children, snapshot, out);
        let start = snapshot.clip_point_utf16(symbol.selection_range.start, Bias::Left);
        let end = snapshot.clip_point_utf16(symbol.selection_range.end, Bias::Right);
        let mut range = start.to_offset(snapshot)..end.to_offset(snapshot);
        if range.is_empty()
            || start != symbol.selection_range.start.0
            || end != symbol.selection_range.end.0
        {
            continue;
        }
        // Flat SymbolInformation may give the entire declaration instead of the name.
        if symbol.selection_range == symbol.range {
            let name = symbol.name.split('(').next().unwrap_or_default().trim();
            if name.is_empty() {
                continue;
            }
            let end =
                snapshot.clip_offset(range.end.min(range.start.saturating_add(4096)), Bias::Left);
            let text = snapshot
                .text_for_range(range.start..end)
                .collect::<String>();
            let identifier = |character: char| character == '_' || character.is_alphanumeric();
            let Some((index, _)) = text.match_indices(name).find(|&(index, _)| {
                !text[..index].ends_with(identifier)
                    && !text[index + name.len()..].starts_with(identifier)
            }) else {
                continue;
            };
            range.start += index;
            range.end = range.start + name.len();
        }
        let implementations = match symbol.kind {
            Class | Interface | Struct | Enum | Method | Property => true,
            Constructor | Function => false,
            // LSP has no TypeAlias kind. Don't treat arbitrary variables or generic parameters as aliases.
            TypeParameter | Variable | Object => {
                let start = range.start.to_point_utf16(snapshot);
                let prefix = snapshot
                    .text_for_range(PointUtf16::new(start.row, 0)..start)
                    .collect::<String>();
                if !matches!(
                    prefix.split_whitespace().last(),
                    Some("type" | "typealias" | "using")
                ) {
                    continue;
                }
                true
            }
            _ => continue,
        };
        out.push(Candidate {
            range,
            implementations,
        });
    }
}

pub enum CountScope {
    Visible(Vec<Range<usize>>),
    Selection(Range<usize>),
}

impl CountScope {
    fn includes(&self, symbol: &Range<usize>) -> bool {
        match self {
            Self::Visible(ranges) => ranges.iter().any(|range| range.contains(&symbol.start)),
            Self::Selection(selection) => {
                symbol.start <= selection.start && selection.end <= symbol.end
            }
        }
    }
}

impl LspStore {
    pub fn supplemental_code_lenses(
        &mut self,
        buffer: &Entity<Buffer>,
        scope: CountScope,
        native: &CodeLensActions,
        cx: &mut Context<Self>,
    ) -> Task<Result<CodeLensActions>> {
        let references = self.language_server_ids_for_request(
            buffer,
            &GetReferences {
                position: PointUtf16::zero(),
                exclude_declaration: true,
            },
            cx,
        );
        let implementations = self.language_server_ids_for_request(
            buffer,
            &GetImplementations {
                position: PointUtf16::zero(),
            },
            cx,
        );
        if (references.is_empty() && implementations.is_empty())
            || self
                .language_server_ids_for_request(buffer, &GetDocumentSymbols, cx)
                .is_empty()
        {
            return Task::ready(Ok(CodeLensActions::default()));
        }
        let snapshot = buffer.read(cx).snapshot();
        let version = snapshot.version().clone();
        let mut provided: HashSet<_> = native
            .iter()
            .filter(|(id, _)| !id.is_supplemental())
            .filter_map(|(_, action)| count_key(action, &snapshot))
            .collect();
        let cached = self
            .latest_lsp_data(buffer, cx)
            .code_lens
            .get_or_insert_default()
            .counts
            .symbols
            .clone();
        let request = cached.is_none().then(|| {
            self.request_lsp(
                buffer.clone(),
                LanguageServerToQuery::FirstCapable,
                GetDocumentSymbols,
                cx,
            )
        });
        let buffer = buffer.clone();
        cx.spawn(async move |store, cx| {
            let symbols = if let Some(request) = request {
                let response = request.await?;
                let symbols: Arc<[Candidate]> = cx
                    .background_spawn({
                        let snapshot = snapshot.clone();
                        async move {
                            let mut candidates = Vec::new();
                            collect_candidates(&response, &snapshot, &mut candidates);
                            candidates.into()
                        }
                    })
                    .await;
                store.update(cx, |store, cx| {
                    if buffer.read(cx).version() == version {
                        store
                            .latest_lsp_data(&buffer, cx)
                            .code_lens
                            .get_or_insert_default()
                            .counts
                            .symbols = Some(symbols.clone());
                    }
                })?;
                symbols
            } else {
                cached.unwrap_or_default()
            };
            let mut pending = Vec::new();
            for symbol in symbols
                .iter()
                .filter(|symbol| scope.includes(&symbol.range))
            {
                for (target, servers) in [
                    (CodeLensTarget::References, &references),
                    (CodeLensTarget::Implementations, &implementations),
                ] {
                    if target == CodeLensTarget::Implementations && !symbol.implementations {
                        continue;
                    }
                    if let Some(&server_id) = servers.iter().min()
                        && provided.insert((symbol.range.start, target))
                    {
                        pending.push((symbol.range.clone(), target, server_id));
                    }
                }
            }
            let tasks = stream::iter(pending).map(|(range, target, server_id)| {
                let mut cx = cx.clone();
                let buffer = buffer.clone();
                let store = store.clone();
                let snapshot = &snapshot;
                let version = &version;
                async move {
                    let position = range.start.to_point_utf16(snapshot);
                    let task = store
                        .update(&mut cx, |store, cx| {
                            (buffer.read(cx).version() == *version).then(|| {
                                store.cached_code_lens_count(
                                    &buffer,
                                    range.start,
                                    position,
                                    target,
                                    cx,
                                )
                            })
                        })
                        .ok()
                        .flatten()?;
                    let count = task.await.log_err().flatten()?;
                    let label = if target == CodeLensTarget::References {
                        "reference"
                    } else {
                        "implementation"
                    };
                    let title = format!("{count} {label}{}", if count == 1 { "" } else { "s" });
                    let id = CodeLensActionId::Supplemental(range.start, target);
                    let action = CodeAction {
                        server_id,
                        range: snapshot.anchor_before(range.start)
                            ..snapshot.anchor_after(range.end),
                        resolved: true,
                        lsp_action: LspAction::CodeLens(lsp::CodeLens {
                            range: language::range_to_lsp(
                                position..range.end.to_point_utf16(snapshot),
                            )
                            .log_err()?,
                            command: Some(lsp::Command::new(title, String::new(), None)),
                            data: None,
                        }),
                    };
                    Some((id, action))
                }
            });
            Ok(tasks
                .buffer_unordered(COUNT_CONCURRENCY)
                .filter_map(std::future::ready)
                .collect()
                .await)
        })
    }

    fn cached_code_lens_count(
        &mut self,
        buffer: &Entity<Buffer>,
        offset: usize,
        position: PointUtf16,
        target: CodeLensTarget,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<u32>>> {
        let now = cx.background_executor().now();
        let epoch = self.count_epoch;
        let cache = &mut self
            .latest_lsp_data(buffer, cx)
            .code_lens
            .get_or_insert_default()
            .counts;
        if cache.epoch != epoch {
            cache.epoch = epoch;
            cache.values.clear();
        }
        let key = (offset, target);
        if let Some(&(expires, value)) = cache.values.get(&key)
            && now < expires
        {
            return Task::ready(Ok(Some(value)));
        }
        let buffer_id = buffer.read(cx).remote_id();
        let version = buffer.read(cx).version();
        let implementations = target == CodeLensTarget::Implementations;
        let task = self.code_lens_count(buffer, position, implementations, cx);
        cx.spawn(async move |store, cx| {
            let Some(count) = task.await? else {
                return Ok(None);
            };
            store.update(cx, |store, cx| {
                if store.count_epoch != epoch {
                    return None;
                }
                let data = store.current_lsp_data(buffer_id)?;
                let lenses = data.code_lens.as_mut()?;
                if data.buffer_version != version || lenses.counts.epoch != epoch {
                    return None;
                }
                let values = &mut lenses.counts.values;
                if values.len() >= MAX_CACHED_COUNTS {
                    values.clear();
                }
                values.insert(
                    key,
                    (cx.background_executor().now() + CACHE_LIFETIME, count),
                );
                Some(count)
            })
        })
    }

    fn code_lens_count(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        implementations: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<u32>>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let buffer = buffer.read(cx);
            let request = client.request(proto::GetCodeLensCount {
                project_id,
                buffer_id: buffer.remote_id().into(),
                position: Some(proto::PointUtf16 {
                    row: position.row,
                    column: position.column,
                }),
                version: serialize_version(&buffer.version()),
                implementations,
            });
            return cx.spawn(async move |_, _| Ok(request.await?.count));
        }
        let ids = if implementations {
            self.language_server_ids_for_request(buffer, &GetImplementations { position }, cx)
        } else {
            self.language_server_ids_for_request(
                buffer,
                &GetReferences {
                    position,
                    exclude_declaration: true,
                },
                cx,
            )
        };
        let Some(file) = buffer.read(cx).file().and_then(|file| file.as_local()) else {
            return Task::ready(Ok(None));
        };
        let path = file.abs_path(cx);
        let scope = buffer.read(cx).snapshot().language_scope_at(position);
        let timeout = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .get_request_timeout();
        let servers = ids
            .into_iter()
            .filter_map(|id| {
                let server = self.language_server_for_id(id)?;
                if scope
                    .as_ref()
                    .is_some_and(|scope| !scope.language_allowed(&server.name()))
                {
                    return None;
                }
                let limit = self
                    .count_limits
                    .entry(id)
                    .or_insert_with(|| Arc::new(async_lock::Semaphore::new(COUNT_CONCURRENCY)))
                    .clone();
                Some((server, limit))
            })
            .collect::<Vec<_>>();
        cx.background_spawn(async move {
            let source = make_lsp_text_document_position(&path, position)?;
            let mut matches = HashSet::default();
            if servers.is_empty() {
                return Ok(None);
            }
            for (server, limit) in servers {
                let _permit = limit.acquire().await;
                // Count raw protocol locations. Normal navigation opens every target buffer.
                let locations = if implementations {
                    let response = server
                        .request::<lsp::request::GotoImplementation>(
                            lsp::GotoImplementationParams {
                                text_document_position_params: source.clone(),
                                work_done_progress_params: Default::default(),
                                partial_result_params: Default::default(),
                            },
                            timeout,
                        )
                        .await
                        .into_response()?;
                    match response {
                        Some(lsp::GotoDefinitionResponse::Scalar(location)) => vec![location],
                        Some(lsp::GotoDefinitionResponse::Array(locations)) => locations,
                        Some(lsp::GotoDefinitionResponse::Link(links)) => links
                            .into_iter()
                            .map(|link| {
                                lsp::Location::new(link.target_uri, link.target_selection_range)
                            })
                            .collect(),
                        None => Vec::new(),
                    }
                } else {
                    server
                        .request::<lsp::request::References>(
                            lsp::ReferenceParams {
                                text_document_position: source.clone(),
                                context: lsp::ReferenceContext {
                                    include_declaration: false,
                                },
                                work_done_progress_params: Default::default(),
                                partial_result_params: Default::default(),
                            },
                            timeout,
                        )
                        .await
                        .into_response()?
                        .unwrap_or_default()
                };
                matches.extend(locations.into_iter().filter(|location| {
                    location.uri != source.text_document.uri
                        || source.position < location.range.start
                        || (source.position > location.range.start
                            && source.position >= location.range.end)
                }));
            }
            Ok(Some(u32::try_from(matches.len())?))
        })
    }

    pub(super) async fn handle_code_lens_count(
        store: Entity<Self>,
        envelope: TypedEnvelope<proto::GetCodeLensCount>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetCodeLensCountResponse> {
        let message = envelope.payload;
        let id = BufferId::new(message.buffer_id)?;
        let buffer = store.read_with(&cx, |store, cx| {
            store.buffer_store.read(cx).get_existing(id)
        })?;
        let version = deserialize_version(&message.version);
        buffer
            .update(&mut cx, |buffer, _| {
                buffer.wait_for_version(version.clone())
            })
            .await?;
        let point = message.position.context("missing code lens position")?;
        let position = PointUtf16::new(point.row, point.column);
        let count = store
            .update(&mut cx, |store, cx| {
                if buffer.read(cx).version() != version
                    || buffer
                        .read(cx)
                        .clip_point_utf16(Unclipped(position), Bias::Left)
                        != position
                {
                    return Task::ready(Ok(None));
                }
                store.code_lens_count(&buffer, position, message.implementations, cx)
            })
            .await?;
        Ok(proto::GetCodeLensCountResponse { count })
    }
}
