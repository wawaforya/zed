use crate::Stream;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub struct Events {
    pending: Vec<u8>,
    sequence: u64,
    pub records: HashMap<String, Value>,
}

#[derive(Default)]
pub struct Update {
    pub documents: bool,
    pub directories: bool,
    pub terminals: bool,
    pub machines: bool,
}

impl Events {
    pub fn directory(record: &Value) -> Option<&str> {
        record["foreground"]["cwd"]
            .as_str()
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| record["cwd"].as_str().filter(|cwd| !cwd.is_empty()))
    }

    pub fn reset(&mut self, snapshot: &Value) -> Result<()> {
        self.sequence = snapshot["seq"].as_u64().context("Missing event sequence")?;
        self.records.clear();
        for record in snapshot["terminals"]
            .as_array()
            .context("Missing terminal snapshot")?
        {
            if record["state"] != "finished"
                && let Some(address) = record["address"].as_str()
            {
                self.records.insert(address.to_owned(), record.clone());
            }
        }
        Ok(())
    }

    pub async fn next(&mut self, stream: &Stream) -> Result<Update> {
        let mut update = Update::default();
        while !update.documents && !update.terminals && !update.machines {
            self.push(&stream.read().await?, &mut update)?;
        }
        Ok(update)
    }

    fn push(&mut self, bytes: &[u8], update: &mut Update) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let message: Value = serde_json::from_slice(&self.pending[..end])?;
            self.pending.drain(..=end);
            let params = &message["params"];
            match message["method"].as_str() {
                Some("heartbeat") => update.machines = true,
                Some("missed") => {
                    self.reset(params)?;
                    update.machines = true;
                    update.documents = true;
                }
                Some("event") => {
                    let sequence = params["seq"].as_u64().context("Missing event sequence")?;
                    if sequence <= self.sequence {
                        continue;
                    }
                    self.sequence = sequence;
                    let data = &params["data"];
                    let kind = params["type"].as_str().unwrap_or_default();
                    if kind == "doc" {
                        update.documents |= data["name"] == "herdr-app";
                        continue;
                    }
                    let Some(address) = params["terminal"].as_str() else {
                        continue;
                    };
                    match kind {
                        "created" | "restarted" => {
                            self.records.insert(address.to_owned(), data.clone());
                            update.directories = true;
                        }
                        "removed" | "finished" => {
                            update.documents = true;
                            self.records.remove(address);
                        }
                        "size" => {
                            if let Some(record) = self.records.get_mut(address) {
                                record["cols"] = data["cols"].clone();
                                record["rows"] = data["rows"].clone();
                            }
                        }
                        "status" | "turn" | "labels" | "title" | "foreground" => {
                            if let Some(record) = self.records.get_mut(address) {
                                record[kind] = if kind == "foreground" {
                                    update.directories |=
                                        record["foreground"]["cwd"] != data["cwd"];
                                    data.clone()
                                } else {
                                    data[kind].clone()
                                };
                            }
                        }
                        _ => continue,
                    }
                    update.terminals = true;
                }
                _ => {}
            }
        }
        ensure!(
            self.pending.len() <= crate::MAX_FRAME,
            "Invalid Herdr event size"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn foreground_directory_overrides_launch_directory() -> Result<()> {
        let mut events = Events::default();
        events.reset(&json!({"seq":1,"terminals":[{"address":"t1","cwd":"/zed"}]}))?;
        for (sequence, data, expected, changed) in [
            (2, json!({"cwd":"/arke"}), "/arke", true),
            (3, json!({"cwd":"/arke","pid":10}), "/arke", false),
            (4, Value::Null, "/zed", true),
        ] {
            let mut update = Update::default();
            let event = json!({"method":"event","params":{"seq":sequence,"type":"foreground","terminal":"t1","data":data}});
            events.push(format!("{event}\n").as_bytes(), &mut update)?;
            assert_eq!(update.directories, changed);
            assert_eq!(Events::directory(&events.records["t1"]), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn fragmented_notifications_and_resync() -> Result<()> {
        let mut events = Events::default();
        let mut update = Update::default();
        for event in [
            json!({"method":"missed","params":{"seq":5,"terminals":[{"address":"box/t1"},{"address":"box/t2","state":"finished"}]}}),
            json!({"method":"event","params":{"type":"turn","seq":6,"terminal":"box/t1","data":{"turn":2}}}),
            json!({"method":"event","params":{"type":"removed","seq":4,"terminal":"box/t1"}}),
        ] {
            for chunk in format!("{event}\n").as_bytes().chunks(3) {
                events.push(chunk, &mut update)?;
            }
        }
        assert!(update.documents && update.terminals && update.machines);
        assert_eq!(events.records["box/t1"]["turn"], 2);
        assert!(!events.records.contains_key("box/t2"));
        Ok(())
    }
}
