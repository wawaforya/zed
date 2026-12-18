mod events;
mod layout;

pub use events::{Events, Update};
pub use layout::{Change, Space, Tab, Target};

use anyhow::{Context, Result, bail, ensure};
use async_channel::{Receiver, Sender};
use parking_lot::Mutex;
use serde_json::{Value, json};
use smol::{
    future,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Command, Stdio},
};
use std::{
    collections::HashMap,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FRAME: usize = 16 * 1024 * 1024;
const DATA: u8 = 0;
const CREDIT: u8 = 1;
const CLOSE: u8 = 2;
const RESIZE: u8 = 3;
const FOCUS: u8 = 4;
const AUTOMATIC_INPUT: u8 = 6;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub kind: String,
    message: String,
}

struct Request {
    response: Sender<Result<Value>>,
    stream: Option<Sender<Vec<u8>>>,
}

#[derive(Default)]
struct Routes {
    pending: HashMap<u64, Request>,
    channels: HashMap<u32, Sender<Vec<u8>>>,
}

type TimerFactory = dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync;

pub struct Client {
    timer: Box<TimerFactory>,
    writer: Sender<Vec<u8>>,
    routes: Arc<Mutex<Routes>>,
    next_request: AtomicU64,
    automatic_input: bool,
}

pub struct Stream {
    client: Arc<Client>,
    channel: u32,
    receiver: Receiver<Vec<u8>>,
    automatic_input: bool,
}

async fn timeout<T>(
    timer: impl Future<Output = ()>,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    future::race(operation, async {
        timer.await;
        bail!("Timed out waiting for herdr-core")
    })
    .await
}

impl Client {
    pub async fn connect() -> Result<Arc<Self>> {
        // Standalone clients run on smol without a GPUI dispatcher.
        Self::connect_at(Path::new("hc"), |duration| async move {
            smol::Timer::at(Instant::now() + duration).await;
        })
        .await
    }

    pub async fn connect_at<F>(
        executable: &Path,
        timer: impl Fn(Duration) -> F + Send + Sync + 'static,
    ) -> Result<Arc<Self>>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let deadline = timer(REQUEST_TIMEOUT);
        let timer: Box<TimerFactory> = Box::new(move |duration| Box::pin(timer(duration)));
        timeout(deadline, Self::handshake(executable, timer)).await
    }

    async fn handshake(executable: &Path, timer: Box<TimerFactory>) -> Result<Arc<Self>> {
        let mut command = Command::new(executable);
        #[cfg(windows)]
        {
            use smol::process::windows::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command
            .arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start hc connect")?;
        let mut input = child.stdin.take().context("Missing hc input")?;
        let mut output = BufReader::new(child.stdout.take().context("Missing hc output")?);
        input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"hello\",\"params\":{\"framed\":true}}\n").await?;
        input.flush().await?;
        let mut line = String::new();
        output.read_line(&mut line).await?;
        let hello: Value = serde_json::from_str(&line).context("Invalid hc hello")?;
        let features = hello["result"]["features"]
            .as_array()
            .context("Missing hc features")?;
        ensure!(
            hello["result"]["generation"] == 1
                && ["framed", "attach", "events"]
                    .iter()
                    .all(|key| features.iter().any(|value| value == key)),
            "Unsupported hc protocol"
        );
        let (writer, queue) = async_channel::unbounded::<Vec<u8>>();
        let routes = Arc::new(Mutex::new(Routes::default()));
        let client = Arc::new(Self {
            timer,
            writer,
            routes: routes.clone(),
            next_request: AtomicU64::new(1),
            automatic_input: features.iter().any(|value| value == "automatic_input"),
        });
        smol::spawn(async move {
            let write = async {
                while let Ok(bytes) = queue.recv().await {
                    input.write_all(&bytes).await?;
                    input.flush().await?;
                }
                Ok(())
            };
            let read = async {
                loop {
                    let mut header = [0; 9];
                    output.read_exact(&mut header).await?;
                    let channel = u32::from_le_bytes(header[..4].try_into()?);
                    let length = u32::from_le_bytes(header[5..].try_into()?) as usize;
                    ensure!(length <= MAX_FRAME, "Oversized hc frame");
                    let mut bytes = vec![0; length];
                    output.read_exact(&mut bytes).await?;
                    routes.lock().dispatch(channel, header[4], bytes)?;
                }
            };
            let result: Result<()> = future::race(read, write).await;
            if let Err(error) = result {
                log::warn!("Herdr disconnected: {error:#}");
            }
            queue.close();
            *routes.lock() = Routes::default();
            drop(child);
        })
        .detach();
        Ok(client)
    }

    fn send(&self, channel: u32, kind: u8, payload: &[u8]) -> Result<()> {
        ensure!(payload.len() <= MAX_FRAME, "Oversized hc request");
        let mut bytes = Vec::with_capacity(9 + payload.len());
        bytes.extend(channel.to_le_bytes());
        bytes.push(kind);
        bytes.extend((payload.len() as u32).to_le_bytes());
        bytes.extend(payload);
        self.writer
            .try_send(bytes)
            .map_err(|_| anyhow::anyhow!("Herdr disconnected"))
    }

    async fn with_timeout<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        timeout((self.timer)(REQUEST_TIMEOUT), operation).await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        stream: Option<Sender<Vec<u8>>>,
    ) -> Result<Value> {
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let message =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let (response, receiver) = async_channel::bounded(1);
        self.routes
            .lock()
            .pending
            .insert(id, Request { response, stream });
        let result = self
            .with_timeout(async {
                self.send(0, DATA, &message)?;
                receiver.recv().await.context("Herdr disconnected")?
            })
            .await;
        self.routes.lock().pending.remove(&id);
        result.with_context(|| format!("Herdr {method}"))
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.request(method, params, None).await
    }

    async fn stream(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
    ) -> Result<(Stream, Value)> {
        // Switching tabs may cancel the caller while attach is still in flight. Finish
        // accepting the reply so the unclaimed stream is detached by its Drop impl.
        let client = self.clone();
        let (send, receive) = async_channel::bounded(1);
        smol::spawn(async move {
            let result = async {
                let (sender, receiver) = async_channel::unbounded();
                let result = client.request(method, params, Some(sender)).await?;
                let channel = stream_channel(&result)?;
                let automatic_input = client.automatic_input && result["automatic_input"] == true;
                Ok((
                    Stream {
                        client,
                        channel,
                        receiver,
                        automatic_input,
                    },
                    result,
                ))
            }
            .await;
            if send.try_send(result).is_err() {
                log::debug!("Cancelled Herdr {method}");
            }
        })
        .detach();
        receive.recv().await.context("Herdr stream cancelled")?
    }

    pub async fn subscribe(self: &Arc<Self>) -> Result<(Stream, Value)> {
        self.stream("events.subscribe", json!({})).await
    }

    pub async fn attach(
        self: &Arc<Self>,
        address: &str,
        cols: u16,
        rows: u16,
        resumed: bool,
    ) -> Result<Stream> {
        let (stream, _) = self
            .stream(
                "terminal.attach",
                json!({"terminal":address,"cols":cols,"rows":rows,"history":10000,"resumed":resumed}),
            )
            .await?;
        Ok(stream)
    }
}

fn stream_channel(result: &Value) -> Result<u32> {
    result["channel"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id != 0)
        .context("Invalid hc channel")
}

impl Routes {
    fn dispatch(&mut self, channel: u32, kind: u8, bytes: Vec<u8>) -> Result<()> {
        if channel == 0 {
            let message: Value = serde_json::from_slice(&bytes)?;
            let Some(request) = message["id"]
                .as_u64()
                .and_then(|id| self.pending.remove(&id))
            else {
                return Ok(());
            };
            let result = if let Some(error) = message.get("error") {
                Err(RpcError {
                    kind: error["data"]["kind"].as_str().unwrap_or_default().into(),
                    message: error["message"].as_str().unwrap_or("RPC error").into(),
                }
                .into())
            } else {
                let result = message["result"].clone();
                // The first paint can immediately follow the reply in the same read.
                if let Some(stream) = request.stream {
                    self.channels.insert(stream_channel(&result)?, stream);
                }
                Ok(result)
            };
            if request.response.try_send(result).is_err() {
                log::debug!("Herdr request cancelled");
            }
        } else if kind == CLOSE {
            self.channels.remove(&channel);
        } else if kind == DATA
            && let Some(sender) = self.channels.get(&channel)
            && sender.try_send(bytes).is_err()
        {
            self.channels.remove(&channel);
        }
        Ok(())
    }
}

impl Stream {
    pub async fn read(&self) -> Result<Vec<u8>> {
        let bytes = self.receiver.recv().await.context("Herdr channel closed")?;
        self.client
            .send(self.channel, CREDIT, &(bytes.len() as u32).to_le_bytes())?;
        Ok(bytes)
    }

    pub fn input(&self, bytes: &[u8], automatic: bool) -> Result<()> {
        let kind = if automatic && self.automatic_input {
            AUTOMATIC_INPUT
        } else {
            DATA
        };
        for chunk in bytes.chunks(64 * 1024) {
            self.client.send(self.channel, kind, chunk)?;
        }
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.client.send(
            self.channel,
            RESIZE,
            &[cols.to_le_bytes(), rows.to_le_bytes()].concat(),
        )
    }

    pub fn focus(&self, focused: bool) -> Result<()> {
        self.client.send(self.channel, FOCUS, &[u8::from(focused)])
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self
            .client
            .routes
            .lock()
            .channels
            .remove(&self.channel)
            .is_some()
            && let Err(error) = self.client.send(self.channel, CLOSE, &[])
        {
            log::debug!("Herdr detach: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_timeout_removes_pending_reply() {
        let (writer, _queue) = async_channel::unbounded();
        let client = Client {
            timer: Box::new(|duration| {
                assert_eq!(duration, Duration::from_secs(15));
                Box::pin(std::future::ready(()))
            }),
            writer,
            routes: Arc::new(Mutex::new(Routes::default())),
            next_request: AtomicU64::new(1),
            automatic_input: false,
        };
        let error = smol::block_on(client.call("machine.list", json!({})))
            .expect_err("the injected deadline has elapsed");
        assert_eq!(
            error.root_cause().to_string(),
            "Timed out waiting for herdr-core"
        );
        assert!(client.routes.lock().pending.is_empty());
    }
}
