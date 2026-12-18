use anyhow::{Context as _, Result, bail, ensure};
use gpui::{App, AppContext as _, Context, Entity};
use herdr::{Client, Events, Target};
use project::Project;
use remote::RemoteConnectionIdentity;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use util::command::new_command;

#[derive(Default)]
pub(super) struct Connection {
    pub client: Option<Arc<Client>>,
    pub revision: u64,
    pub heartbeat: u64,
    pub machines: Value,
    pub records: std::collections::HashMap<String, Value>,
    pub error: Option<String>,
    _subscription_task: Option<gpui::Task<()>>,
}

impl Connection {
    pub fn directory(&self, address: &str) -> Option<&std::path::Path> {
        let record = self.records.get(address)?;
        Events::directory(record).map(std::path::Path::new)
    }

    pub fn start(executable: PathBuf, cx: &mut Context<Self>) -> Self {
        let task = cx.spawn(async move |this, cx| {
            loop {
                let result: Result<()> = async {
                    let client = cx
                        .background_spawn({
                            let executable = executable.clone();
                            let executor = cx.background_executor().clone();
                            async move {
                                Client::connect_at(&executable, move |duration| {
                                    executor.timer(duration)
                                })
                                .await
                            }
                        })
                        .await?;
                    let (stream, snapshot) = client.subscribe().await?;
                    let mut events = Events::default();
                    events.reset(&snapshot)?;
                    let mut machines = client.call("machine.list", json!({})).await?;
                    let mut documents = true;
                    let mut heartbeat = false;
                    loop {
                        this.update(cx, |this, cx| {
                            this.client = Some(client.clone());
                            this.error = None;
                            if documents || this.machines != machines {
                                this.machines = machines.clone();
                                this.revision += 1;
                            }
                            if heartbeat {
                                this.heartbeat += 1;
                            }
                            this.records = events.records.clone();
                            cx.notify();
                        })?;
                        let update = events.next(&stream).await?;
                        documents = update.documents || update.directories;
                        heartbeat = update.machines;
                        if heartbeat {
                            machines = client.call("machine.list", json!({})).await?;
                        }
                    }
                }
                .await;
                if let Err(error) = result {
                    let missing = error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                    if this
                        .update(cx, |this, cx| {
                            this.error = Some(format!("{error:#}"));
                            this.client = None;
                            this.revision += 1;
                            cx.notify();
                        })
                        .is_err()
                        || missing
                    {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_secs(5)).await;
                }
            }
        });
        Self {
            _subscription_task: Some(task),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Location {
    folder: String,
    windows: bool,
    ssh: Option<(String, Option<String>, Option<u16>)>,
}

impl Location {
    pub fn for_project(project: &Entity<Project>, cx: &App) -> Option<Self> {
        let project = project.read(cx);
        let root = project
            .visible_worktrees(cx)
            .find(|root| !root.read(cx).is_single_file())?;
        let folder = root.read(cx).abs_path();
        let windows = project.path_style(cx).is_windows();
        let path = folder.to_str()?;
        let folder = if windows {
            path.strip_prefix(r"\\?\").unwrap_or(path)
        } else {
            path
        }
        .to_owned();
        let ssh = match project.remote_connection_identity(cx) {
            Some(RemoteConnectionIdentity::Ssh {
                host,
                username,
                port,
            }) => Some((
                host.into_owned(),
                username.map(|user| user.into_owned()),
                port,
            )),
            None if project.is_local() => None,
            _ => return None,
        };
        Some(Self {
            folder,
            windows,
            ssh,
        })
    }

    pub async fn resolve(&self, machines: &Value) -> Result<Target> {
        let machine = if let Some((host, user, port)) = &self.ssh {
            let desired = ssh_identity(host, user.as_deref(), *port).await?;
            let mut matched = None;
            for machine in machines["machines"]
                .as_array()
                .context("Missing Herdr machine list")?
            {
                if machine["temporary"] == true
                    || machine["via"] == true
                    || !machine["session"].is_null()
                {
                    continue;
                }
                let Some(target) = machine["target"].as_str() else {
                    continue;
                };
                let (target, port) = split_target(target);
                match ssh_identity(target, None, port).await {
                    Ok(identity) if identity == desired => {}
                    Ok(_) => continue,
                    Err(error) => {
                        log::debug!("Unable to resolve Herdr SSH target: {error:#}");
                        continue;
                    }
                }
                ensure!(
                    matched.is_none(),
                    "More than one Herdr machine matches {host}"
                );
                matched = Some(machine);
            }
            let machine = matched.with_context(|| {
                format!("No Herdr machine matches {host}. Register it with hc machine add.")
            })?;
            let name = machine["name"]
                .as_str()
                .context("Missing Herdr machine name")?;
            if machine["state"] != "connected" {
                bail!("Herdr machine {name} is offline");
            }
            Some(name.to_owned())
        } else {
            None
        };
        Ok(Target {
            machine,
            folder: self.folder.clone(),
            windows: self.windows,
        })
    }
}

fn split_target(target: &str) -> (&str, Option<u16>) {
    let target = target
        .strip_prefix("ssh://")
        .unwrap_or(target)
        .trim_end_matches('/');
    if let Some((host, port)) = target.rsplit_once(':')
        && (!host.contains(':') || host.ends_with(']'))
        && let Ok(port) = port.parse()
    {
        return (host, Some(port));
    }
    (target, None)
}

// Machine names are arbitrary aliases. Resolve the effective account and port on both
// sides without opening another SSH session or falling back to the local core.
async fn ssh_identity(
    target: &str,
    user: Option<&str>,
    port: Option<u16>,
) -> Result<(String, String, u16)> {
    ensure!(
        !target.starts_with('-') && !target.contains(char::is_whitespace),
        "Invalid SSH destination"
    );
    let mut command = new_command("ssh");
    command.arg("-G");
    if let Some(user) = user {
        command.arg("-l").arg(user);
    }
    if let Some(port) = port {
        command.arg("-p").arg(port.to_string());
    }
    let output = command.arg(target).output().await?;
    ensure!(
        output.status.success(),
        "Could not resolve SSH target {target}"
    );
    let config = String::from_utf8(output.stdout)?;
    let get = |prefix: &str| {
        config
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .context("Incomplete ssh -G output")
    };
    Ok((
        get("hostname ")?.to_ascii_lowercase(),
        get("user ")?.to_owned(),
        get("port ")?.parse()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ssh_ports() {
        assert_eq!(split_target("ssh://dev@box:2222/"), ("dev@box", Some(2222)));
        assert_eq!(split_target("[::1]:2323"), ("[::1]", Some(2323)));
        assert_eq!(split_target("::1"), ("::1", None));
    }

    #[test]
    #[ignore = "Requires HERDR_TEST_HOST, HERDR_TEST_USER and HERDR_TEST_MACHINE"]
    fn live_machine_resolution() -> Result<()> {
        smol::block_on(async {
            let client = Client::connect().await?;
            let machines = client.call("machine.list", json!({})).await?;
            let location = Location {
                folder: "/tmp".into(),
                windows: false,
                ssh: Some((
                    std::env::var("HERDR_TEST_HOST")?,
                    Some(std::env::var("HERDR_TEST_USER")?),
                    None,
                )),
            };
            let target = location.resolve(&machines).await?;
            assert_eq!(target.machine, Some(std::env::var("HERDR_TEST_MACHINE")?));
            assert!(location.resolve(&json!({"machines":[]})).await.is_err());
            target
                .visible_space(&client, Default::default(), |_| Ok(None))
                .await?;
            Ok(())
        })
    }
}
