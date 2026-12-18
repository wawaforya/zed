use crate::{Client, RpcError};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub machine: Option<String>,
    pub folder: String,
    pub windows: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Space {
    pub id: String,
    pub tabs: Vec<Tab>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub addresses: Vec<String>,
    pub single: bool,
}

pub enum Change {
    Rename { tab: String, name: String },
    Move { tab: String, to: String },
    Close { tab: String, address: String },
}

struct Document {
    version: u64,
    value: Value,
}

fn normalize(folder: &str, windows: bool) -> String {
    if windows {
        folder
            .strip_prefix(r"\\?\")
            .unwrap_or(folder)
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase()
    } else {
        folder.trim_end_matches('/').to_string()
    }
}

fn id(value: &Value) -> Result<&str> {
    value["id"]
        .as_str()
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .context("Invalid Herdr layout ID")
}

fn terminals(node: &Value, addresses: &mut Vec<String>) {
    if node["type"] == "block"
        && let Some(address) = node["content"]["terminal"].as_str()
        && !address.is_empty()
        && !address.contains('/')
    {
        addresses.push(address.to_string());
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            terminals(child, addresses);
        }
    }
}

impl Target {
    pub fn address(&self, local: &str) -> String {
        match &self.machine {
            Some(machine) => format!("{machine}/{local}"),
            None => local.to_string(),
        }
    }

    pub fn project_path(&self) -> String {
        normalize(&self.folder, self.windows)
    }

    fn find_id(value: &Value, space_id: &str) -> Result<Option<usize>> {
        let mut matches = value["spaces"]
            .as_array()
            .context("Unsupported Herdr layout")?
            .iter()
            .enumerate()
            .filter(|(_, space)| space["id"] == space_id);
        let index = matches.next().map(|(index, _)| index);
        ensure!(matches.next().is_none(), "Duplicate Herdr Space ID");
        Ok(index)
    }

    fn parse(&self, space: &Value) -> Result<Space> {
        let mut tabs = Vec::new();
        for tab in space["tabs"].as_array().context("Invalid Herdr tabs")? {
            let mut addresses = Vec::new();
            let root = &tab["root"];
            terminals(root, &mut addresses);
            let single = addresses.len() == 1
                && root["type"] == "row"
                && root["children"]
                    .as_array()
                    .is_some_and(|children| children.len() == 1 && children[0]["type"] == "block")
                && root.get("floating").is_none()
                && root["children"][0].get("floating").is_none();
            let tab_id = id(tab)?;
            ensure!(
                !tabs.iter().any(|t: &Tab| t.id == tab_id),
                "Duplicate Herdr tab ID"
            );
            tabs.push(Tab {
                id: tab_id.to_owned(),
                name: tab["name"].as_str().unwrap_or_default().to_owned(),
                addresses: addresses
                    .iter()
                    .map(|address| self.address(address))
                    .collect(),
                single,
            });
        }
        Ok(Space {
            id: id(space)?.to_owned(),
            tabs,
        })
    }

    async fn document(&self, client: &Client) -> Result<Document> {
        let mut result = client
            .call("doc.get", json!({"name":"herdr-app","on":self.machine}))
            .await?;
        let version = result["version"]
            .as_u64()
            .context("Missing layout version")?;
        let mut value = result.get_mut("value").context("Missing layout")?.take();
        if value.is_null() {
            value = json!({"spaces":[]});
        }
        Ok(Document { version, value })
    }

    async fn resolve<F: Future<Output = Result<Option<String>>>>(
        &self,
        value: &Value,
        directories: &HashMap<String, String>,
        binding: impl Fn(&str) -> Result<Option<String>>,
        git_root: impl Fn(String) -> F,
    ) -> Result<Option<Space>> {
        let path = self.project_path();
        let mut bound = None;
        let mut candidates = Vec::new();
        for space in value["spaces"]
            .as_array()
            .context("Unsupported Herdr layout")?
        {
            let space_id = id(space)?;
            match binding(&self.address(space_id))? {
                Some(folder) if folder == path => {
                    ensure!(
                        bound.is_none(),
                        "Multiple Herdr Spaces bound to this project"
                    );
                    bound = Some(space);
                }
                Some(_) => continue,
                None => candidates.push(space),
            }
        }
        if let Some(space) = bound {
            return self.parse(space).map(Some);
        }

        let mut direct = Vec::new();
        let mut fallback = Vec::new();
        for candidate in candidates {
            let space = self.parse(candidate)?;
            // Herdr names a Space after its first terminal's checkout. The saved folder
            // can be inherited from a different project when the Space was created.
            let cwd = space
                .tabs
                .iter()
                .flat_map(|tab| &tab.addresses)
                .filter_map(|address| directories.get(address))
                .find(|cwd| !cwd.is_empty());
            if let Some(cwd) = cwd {
                let directory = normalize(cwd, self.windows);
                if directory == path
                    || (directory
                        .strip_prefix(&path)
                        .is_some_and(|rest| rest.starts_with('/'))
                        && git_root(cwd.clone())
                            .await?
                            .is_some_and(|root| normalize(&root, self.windows) == path))
                {
                    direct.push(space);
                }
            } else if candidate["folder"]
                .as_str()
                .is_some_and(|folder| !folder.is_empty() && normalize(folder, self.windows) == path)
            {
                fallback.push(space);
            }
        }
        let mut matches = if direct.is_empty() { fallback } else { direct };
        ensure!(
            matches.len() <= 1,
            "Multiple Herdr Spaces match this directory"
        );
        Ok(matches.pop())
    }

    pub async fn visible_space(
        &self,
        client: &Client,
        mut directories: HashMap<String, String>,
        binding: impl Fn(&str) -> Result<Option<String>>,
    ) -> Result<(u64, Option<Space>)> {
        let document = self.document(client).await?;
        // A doc event can beat the corresponding terminal event. Verify missing
        // records before trusting a fallback folder, especially after a relay outage.
        for space in document.value["spaces"]
            .as_array()
            .context("Unsupported Herdr layout")?
        {
            for tab in space["tabs"].as_array().context("Invalid Herdr tabs")? {
                let mut addresses = Vec::new();
                terminals(&tab["root"], &mut addresses);
                for local in addresses {
                    let address = self.address(&local);
                    if directories.contains_key(&address) {
                        continue;
                    }
                    match client
                        .call("terminal.get", json!({"terminal":address}))
                        .await
                    {
                        Ok(record) if record["state"] == "finished" => continue,
                        Ok(record) => {
                            directories.insert(
                                address,
                                crate::Events::directory(&record)
                                    .unwrap_or_default()
                                    .to_owned(),
                            );
                        }
                        Err(error)
                            if error
                                .downcast_ref::<RpcError>()
                                .is_some_and(|error| error.kind == "not_found") =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        let mut space = self.resolve(&document.value, &directories, binding, |cwd| async move {
            let result = client.call("machine.exec", json!({
                "on": self.machine, "argv": ["git", "-C", cwd, "rev-parse", "--show-toplevel"], "timeout": 3
            })).await?;
            if result["code"] != 0 {
                return Ok(None);
            }
            let bytes = STANDARD.decode(result["stdout"].as_str().context("Missing git output")?)?;
            Ok(Some(String::from_utf8(bytes)?.trim_end_matches(['\r', '\n']).to_owned()))
        }).await?;
        if let Some(space) = &mut space {
            space.tabs.retain_mut(|tab| {
                // Only prune the visible addresses. A split with one live pane is still
                // a complex layout and must not become a closable single-terminal tab.
                tab.addresses
                    .retain(|address| directories.contains_key(address));
                !tab.single || !tab.addresses.is_empty()
            });
        }
        Ok((document.version, space))
    }

    async fn save(
        &self,
        client: &Client,
        mut doc: Document,
        apply: impl Fn(&mut Value) -> Result<()>,
    ) -> Result<()> {
        for _ in 0..4 {
            let mut value = doc.value.clone();
            apply(&mut value)?;
            if doc.value == value {
                return Ok(());
            }
            let result = client.call("doc.set", json!({"name":"herdr-app","on":self.machine,"version":doc.version,"value":value})).await;
            match result {
                Ok(_) => return Ok(()),
                Err(error)
                    if error
                        .downcast_ref::<RpcError>()
                        .is_some_and(|error| error.kind == "conflict") =>
                {
                    doc = self.document(client).await?
                }
                Err(error) => return Err(error),
            }
        }
        bail!("Herdr layout changed repeatedly. Please try again.")
    }

    pub async fn create(
        &self,
        client: &Client,
        existing: Option<&str>,
        version: u64,
    ) -> Result<String> {
        let document = self.document(client).await?;
        let fresh = |prefix: &str| format!("{prefix}{}", Uuid::new_v4().simple());
        let space_id = if let Some(space_id) = existing {
            Self::find_id(&document.value, space_id)?.context("Space no longer exists")?;
            space_id.to_owned()
        } else {
            ensure!(
                document.version == version,
                "Herdr layout changed; try again"
            );
            fresh("sp")
        };
        let tab_id = fresh("tb");
        let pane_id = fresh("p");
        let record = client
            .call(
                "terminal.run",
                json!({
                    "on": self.machine, "cwd": self.folder, "argv": [], "keep": true,
                    "env": {"TERM": "xterm-256color", "COLORTERM": "truecolor"},
                    "labels": {"herdr.space": space_id, "herdr.tab": tab_id, "herdr.seen": "0"}
                }),
            )
            .await?;
        let address = record["address"]
            .as_str()
            .context("Missing terminal address")?;
        let local = address
            .rsplit('/')
            .next()
            .context("Invalid terminal address")?;
        ensure!(
            self.address(local) == address,
            "Unexpected machine for terminal {address}"
        );
        let tab = json!({
            "id": tab_id, "name": "",
            "root": {"id": tab_id, "type": "row", "children": [
                {"id": pane_id, "type": "block", "content": {"terminal": local}}
            ]}
        });
        // The desktop client can adopt the labelled terminal before we commit its tab.
        self.save(client, document, |value| {
            let index = match Self::find_id(value, &space_id)? {
                Some(index) => index,
                None => {
                    ensure!(existing.is_none(), "Space removed during creation");
                    let spaces = value["spaces"]
                        .as_array_mut()
                        .context("Invalid Herdr document")?;
                    spaces.push(
                        json!({"id": space_id, "name": "", "folder": self.folder, "tabs": []}),
                    );
                    spaces.len() - 1
                }
            };
            let space = &mut value["spaces"][index];
            let tabs = space["tabs"].as_array_mut().context("Invalid Herdr tabs")?;
            if !tabs.iter().any(|tab| tab["id"] == tab_id) {
                tabs.push(tab.clone());
            }
            Ok(())
        })
        .await
        .with_context(|| format!("Terminal {address} started but layout sync failed"))?;
        Ok(tab_id)
    }

    fn apply(&self, value: &mut Value, space_id: &str, change: &Change) -> Result<()> {
        let index = Self::find_id(value, space_id)?.context("Space no longer exists")?;
        let space = &mut value["spaces"][index];
        let tabs = space["tabs"].as_array_mut().context("Invalid Herdr tabs")?;
        let find = |target: &str| {
            tabs.iter()
                .position(|tab| tab["id"] == target)
                .context("Tab no longer exists")
        };
        match change {
            Change::Rename { tab, name } => {
                let index = find(tab)?;
                tabs[index]["name"] = json!(name);
            }
            Change::Move { tab, to } => {
                let source = find(tab)?;
                let destination = find(to)?;
                let moved = tabs.remove(source);
                tabs.insert(destination, moved);
            }
            Change::Close { tab, .. } => {
                let position = find(tab)?;
                tabs.remove(position);
                if tabs.is_empty() {
                    value["spaces"]
                        .as_array_mut()
                        .context("Invalid Herdr document")?
                        .remove(index);
                }
            }
        }
        Ok(())
    }

    pub async fn change(&self, client: &Client, space_id: &str, change: Change) -> Result<()> {
        let document = self.document(client).await?;
        let index = Self::find_id(&document.value, space_id)?.context("Space no longer exists")?;
        let space = self.parse(&document.value["spaces"][index])?;
        if let Change::Close { tab, address } = &change {
            ensure!(
                space.id == space_id
                    && space
                        .tabs
                        .iter()
                        .any(|t| t.id == *tab && t.single && t.addresses.first() == Some(address)),
                "Tab layout changed; refusing to close"
            );
            match client
                .call("terminal.get", json!({"terminal":address}))
                .await
            {
                Ok(record) if record["state"] == "live" => {
                    ensure!(
                        record["labels"]["herdr.space"] == space_id
                            && record["labels"]["herdr.tab"] == *tab,
                        "Terminal ownership changed"
                    );
                    client
                        .call("terminal.kill", json!({"terminal":address}))
                        .await?;
                }
                Err(error)
                    if !error
                        .downcast_ref::<RpcError>()
                        .is_some_and(|e| e.kind == "not_found") =>
                {
                    return Err(error);
                }
                _ => {}
            }
        }
        self.save(client, document, |value| {
            if let Change::Close { tab, address } = &change {
                let Some(index) = Self::find_id(value, space_id)? else {
                    return Ok(());
                };
                let space = self.parse(&value["spaces"][index])?;
                let Some(current) = space.tabs.iter().find(|t| t.id == *tab) else {
                    return Ok(());
                };
                ensure!(
                    current.single && current.addresses.first() == Some(address),
                    "Layout changed during close"
                );
            }
            self.apply(value, space_id, &change)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(id: &str, folder: &str, terminal: &str) -> Value {
        json!({"id":id,"folder":folder,"tabs":[{"id":"tab","root":{"type":"row","children":[
            {"type":"block","content":{"terminal":terminal}}
        ]}}]})
    }

    fn resolve(
        target: &Target,
        layout: &Value,
        directories: &HashMap<String, String>,
    ) -> Result<Option<Space>> {
        smol::block_on(target.resolve(layout, directories, |_| Ok(None), async |_| Ok(None)))
    }

    #[test]
    fn inherited_folders_do_not_steal_another_projects_terminals() -> Result<()> {
        let mut layout = json!({"spaces":[
            space("arke", "C:/zed", "t1"), space("dot", "C:/arke", "t2"),
            space("nyaterm", "C:/dot", "t3"), space("zed", "", "t4")
        ]});
        let directories = HashMap::from([
            ("t1".into(), "C:/arke".into()),
            ("t2".into(), "C:/dot".into()),
            ("t3".into(), "C:/nyaterm".into()),
            ("t4".into(), "C:/zed".into()),
        ]);
        let mut target = Target {
            machine: None,
            folder: String::new(),
            windows: true,
        };
        for project in ["arke", "dot", "nyaterm", "zed"] {
            target.folder = format!(r"C:\{project}");
            assert_eq!(
                resolve(&target, &layout, &directories)?
                    .context("Missing project")?
                    .id,
                project
            );
        }
        target.apply(
            &mut layout,
            "zed",
            &Change::Rename {
                tab: "tab".into(),
                name: "Build".into(),
            },
        )?;
        assert_eq!(layout["spaces"][3]["tabs"][0]["name"], "Build");
        assert!(layout["spaces"][0]["tabs"][0]["name"].is_null());
        layout["spaces"].as_array_mut().context("Spaces")?.pop();
        assert!(resolve(&target, &layout, &directories)?.is_none());
        assert!(
            target
                .apply(
                    &mut layout,
                    "zed",
                    &Change::Close {
                        tab: "tab".into(),
                        address: "t4".into()
                    }
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn bindings_survive_cd_and_are_machine_scoped() -> Result<()> {
        let target = Target {
            machine: Some("box".into()),
            folder: "/repo".into(),
            windows: false,
        };
        let layout = json!({"spaces":[space("a", "/old", "t1"), space("b", "", "t2")]});
        let directories = HashMap::from([
            ("box/t1".into(), "/elsewhere".into()),
            ("box/t2".into(), "/repo".into()),
            ("t1".into(), "/repo".into()),
        ]);
        let binding = |key: &str| Ok((key == "box/a").then(|| "/repo".to_owned()));
        let bound =
            smol::block_on(target.resolve(&layout, &directories, binding, async |_| Ok(None)))?;
        assert_eq!(bound.context("Missing binding")?.id, "a");
        let other = Target {
            folder: "/elsewhere".into(),
            ..target.clone()
        };
        assert!(
            smol::block_on(other.resolve(&layout, &directories, binding, async |_| Ok(None)))?
                .is_none()
        );
        let removed = json!({"spaces":[space("b", "", "t2")]});
        let replacement =
            smol::block_on(target.resolve(&removed, &directories, binding, async |_| Ok(None)))?;
        assert_eq!(replacement.context("Missing replacement")?.id, "b");
        Ok(())
    }

    #[test]
    fn git_checkout_beats_folder_but_not_another_live_match() -> Result<()> {
        let target = Target {
            machine: Some("box".into()),
            folder: "/repo".into(),
            windows: false,
        };
        let layout = json!({"spaces":[space("fallback", "/repo", "t0"), space("main", "", "t1"), space("nested", "/repo", "t2")]});
        let mut directories = HashMap::from([
            ("box/t1".into(), "/repo/src".into()),
            ("box/t2".into(), "/repo/wt/src".into()),
        ]);
        let git = async |cwd: String| Ok(cwd.strip_suffix("/src").map(str::to_owned));
        let matched = smol::block_on(target.resolve(&layout, &directories, |_| Ok(None), git))?;
        assert_eq!(matched.context("Missing checkout")?.id, "main");
        directories.insert("box/t0".into(), "/repo".into());
        assert!(smol::block_on(target.resolve(&layout, &directories, |_| Ok(None), git)).is_err());
        Ok(())
    }

    #[test]
    fn worktrees_and_nested_tabs_are_isolated() -> Result<()> {
        let target = Target {
            machine: Some("box".into()),
            folder: "/worktrees/repo/a/repo".into(),
            windows: false,
        };
        let mut layout = json!({"extension":42,"spaces":[
            {"id":"main","folder":"/repo","tabs":[]},
            {"id":"a","folder":"/worktrees/repo/a/repo/","tabs":[
                {"id":"split","extra":true,"root":{"type":"row","children":[
                    {"type":"block","content":{"terminal":"t1"}},
                    {"type":"column","children":[{"type":"block","content":{"terminal":"t2"}}]}
                ]}},
                {"id":"other","root":{"type":"future","unknown":true}}
            ]}
        ]});
        let initial = layout.clone();
        let parsed = resolve(&target, &layout, &HashMap::new())?.context("Missing worktree")?;
        assert_eq!(parsed.tabs[0].addresses, ["box/t1", "box/t2"]);
        assert!(!parsed.tabs[0].single);
        target.apply(
            &mut layout,
            "a",
            &Change::Rename {
                tab: "split".into(),
                name: "Build".into(),
            },
        )?;
        target.apply(
            &mut layout,
            "a",
            &Change::Move {
                tab: "split".into(),
                to: "other".into(),
            },
        )?;
        assert_eq!(layout["extension"], 42);
        assert_eq!(layout["spaces"][0], initial["spaces"][0]);
        let tabs = &layout["spaces"][1]["tabs"];
        assert_eq!(tabs[0], initial["spaces"][1]["tabs"][1]);
        assert_eq!(tabs[1]["name"], "Build");
        assert_eq!(tabs[1]["extra"], true);
        assert_eq!(tabs[1]["root"], initial["spaces"][1]["tabs"][0]["root"]);
        Ok(())
    }

    #[test]
    fn windows_paths_and_ambiguous_spaces() -> Result<()> {
        let target = Target {
            machine: None,
            folder: r"\\?\C:\work\App".into(),
            windows: true,
        };
        let mut layout = json!({"spaces":[{"id":"a","folder":"c:/work/app/","tabs":[]}]});
        assert!(resolve(&target, &layout, &HashMap::new())?.is_some());
        let duplicate = layout["spaces"][0].clone();
        layout["spaces"]
            .as_array_mut()
            .context("Spaces")?
            .push(duplicate);
        assert!(resolve(&target, &layout, &HashMap::new()).is_err());
        assert!(resolve(&target, &json!({"new_format":true}), &HashMap::new()).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "Requires HERDR_TEST_PROJECTS mapping local directories to expected terminal addresses"]
    fn live_project_resolution() -> Result<()> {
        smol::block_on(async {
            let projects: HashMap<String, Vec<String>> =
                serde_json::from_str(&std::env::var("HERDR_TEST_PROJECTS")?)?;
            let client = Client::connect().await?;
            let (_stream, snapshot) = client.subscribe().await?;
            let mut events = crate::Events::default();
            events.reset(&snapshot)?;
            let directories: HashMap<_, _> = events
                .records
                .iter()
                .map(|(address, record)| {
                    (
                        address.clone(),
                        crate::Events::directory(record)
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .collect();
            for (folder, expected) in projects {
                let target = Target {
                    machine: None,
                    folder,
                    windows: cfg!(windows),
                };
                let (version, space) = target
                    .visible_space(&client, directories.clone(), |_| Ok(None))
                    .await?;
                let addresses: Vec<_> = space
                    .into_iter()
                    .flat_map(|s| s.tabs)
                    .flat_map(|tab| tab.addresses)
                    .collect();
                println!("v{version} {}: {addresses:?}", target.folder);
                assert_eq!(addresses, expected);
            }
            Ok(())
        })
    }

    #[test]
    #[ignore = "Requires an empty HC_SESSION with the zed-test- prefix"]
    fn live_layout_round_trip() -> Result<()> {
        ensure!(
            std::env::var("HC_SESSION")?.starts_with("zed-test-")
                && std::env::var_os("HC_SOCKET").is_none(),
            "Use an isolated test session"
        );
        smol::block_on(async {
            let client = Client::connect().await?;
            let other = Client::connect().await?;
            let target = Target {
                machine: None,
                folder: std::env::current_dir()?.to_string_lossy().into_owned(),
                windows: cfg!(windows),
            };
            ensure!(
                target.document(&client).await?.value == json!({"spaces":[]}),
                "Expected an empty test session"
            );
            let (stream, snapshot) = other.subscribe().await?;
            let mut events = crate::Events::default();
            events.reset(&snapshot)?;
            let first = target
                .create(&client, None, target.document(&client).await?.version)
                .await?;
            client
                .with_timeout(async {
                    while !events.next(&stream).await?.documents {}
                    Ok(())
                })
                .await?;
            let document = target.document(&other).await?;
            target
                .save(&other, document, |value| {
                    value["spaces"][0]["folder"] = json!("inherited-from-another-project");
                    Ok(())
                })
                .await?;
            let checkout = Target {
                folder: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .ancestors()
                    .nth(2)
                    .context("Zed checkout")?
                    .to_string_lossy()
                    .into_owned(),
                ..target.clone()
            };
            let (_, from_subdirectory) = checkout
                .visible_space(&other, HashMap::new(), |_| Ok(None))
                .await?;
            let stale = target.document(&other).await?;
            let (version, space) = target
                .visible_space(&other, HashMap::new(), |_| Ok(None))
                .await?;
            assert_eq!(from_subdirectory, space);
            let space = space.context("Missing Space")?;
            let second = target.create(&client, Some(&space.id), version).await?;
            let (_, space) = target
                .visible_space(&other, HashMap::new(), |_| Ok(None))
                .await?;
            let space = space.context("Missing Space")?;
            ensure!(space.tabs.len() == 2, "Missing tabs");
            target
                .save(&other, stale, |value| {
                    target.apply(
                        value,
                        &space.id,
                        &Change::Rename {
                            tab: first.clone(),
                            name: "Renamed".into(),
                        },
                    )
                })
                .await?;
            target
                .change(
                    &other,
                    &space.id,
                    Change::Move {
                        tab: first.clone(),
                        to: second.clone(),
                    },
                )
                .await?;
            let (_, updated) = target
                .visible_space(&client, HashMap::new(), |_| Ok(None))
                .await?;
            let updated = updated.context("Missing updated Space")?;
            assert_eq!(updated.tabs[0].id, second);
            assert_eq!(updated.tabs[1].name, "Renamed");
            for tab in updated.tabs {
                target
                    .change(
                        &client,
                        &space.id,
                        Change::Close {
                            tab: tab.id,
                            address: tab.addresses[0].clone(),
                        },
                    )
                    .await?;
            }
            assert!(
                target
                    .visible_space(&other, HashMap::new(), |_| Ok(None))
                    .await?
                    .1
                    .is_none()
            );
            Ok(())
        })
    }
}
