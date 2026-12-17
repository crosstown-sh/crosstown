use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

pub struct Client {
    child: Child,
    reader: mpsc::Receiver<String>,
}
impl Drop for Client {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
impl Client {
    pub fn new(cmd: &mut Command) -> Self {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, reader) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut c = Self { child, reader };
        c.send(json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
        let init = c.read();
        assert_eq!(init["result"]["capabilities"]["tools"], json!({}));
        c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        c
    }
    pub fn raw(&mut self, body: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{body}").unwrap();
    }
    pub fn send(&mut self, msg: Value) {
        self.raw(&msg.to_string());
    }
    pub fn read(&self) -> Value {
        serde_json::from_str(&self.reader.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap()
    }
    pub fn start(&mut self, id: u32, name: &str, args: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}));
    }
    pub fn call(&mut self, name: &str, args: Value) -> Value {
        self.start(11, name, args);
        let msg = self.read();
        assert_eq!(msg["id"], 11, "{msg}");
        assert!(msg["error"].is_null(), "{msg}");
        msg["result"]["structuredContent"].clone()
    }
    pub fn ok(&mut self, name: &str, args: Value) -> String {
        let msg = self.call(name, args);
        assert_eq!(msg["exit"], 0, "{msg}");
        msg["stdout"].as_str().unwrap().trim().into()
    }
    pub fn json(&mut self, name: &str, args: Value) -> Value {
        serde_json::from_str(&self.ok(name, args)).unwrap()
    }
}
