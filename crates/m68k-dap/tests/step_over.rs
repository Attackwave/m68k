//! Stepping over a call, against a fake stub that keeps one breakpoint per
//! address as the UAE one does.

use std::io::{self, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use m68k_asm::amiga_hunk_writer::generate_relocatable_hunk_exe;
use m68k_asm::assembler::Assembler;
use m68k_dap::{Msg, Session, rsp};
use serde_json::{Value, json};

const LOAD: u32 = 0x2_0000;
/// The call is at LOAD, its return address at LOAD + 2 (line 2), `sub` at
/// LOAD + 6 (line 4).
const SOURCE: &str = "start: bsr.s sub\n moveq #1,d0\n rts\nsub: rts\n";

struct Out(Sender<Value>, Vec<u8>);

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let text = String::from_utf8(std::mem::take(&mut self.1)).unwrap();
        let body = text.split("\r\n\r\n").nth(1).unwrap();
        self.0.send(serde_json::from_str(body).unwrap()).ok();
        Ok(())
    }
}

/// `continue` runs to `stop_at`, which must hold a breakpoint; `None` never
/// stops, like a call that does not return.
fn stub(listener: TcpListener, code: Vec<u8>, set: Arc<Mutex<Vec<u32>>>, stop_at: Option<u32>) {
    let (mut sock, _) = listener.accept().unwrap();
    let reader = sock.try_clone().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || rsp::read_packets(reader, |p| tx.send(p).unwrap()));
    let mut pc = LOAD;
    let hex = |s: &str| u32::from_str_radix(s, 16).unwrap();
    for packet in rx {
        let reply = match packet.as_str() {
            "qOffsets" => format!("{LOAD:x}"),
            "g" => (0..18)
                .map(|r| format!("{:08x}", if r == 17 { pc } else { 0 }))
                .collect(),
            "vCont;c:1" => match stop_at {
                Some(at) => {
                    assert!(set.lock().unwrap().contains(&at));
                    pc = at;
                    "T05swbreak:;thread:1;".into()
                }
                None => continue,
            },
            p if p.starts_with('m') => {
                let (addr, len) = p[1..].split_once(',').unwrap();
                (hex(addr)..hex(addr) + hex(len))
                    .map(|a| code.get((a - LOAD) as usize).copied().unwrap_or(0))
                    .map(|b| format!("{b:02x}"))
                    .collect()
            }
            p if p.starts_with("Z0,") => {
                let mut set = set.lock().unwrap();
                if !set.contains(&hex(&p[3..])) {
                    set.push(hex(&p[3..]));
                }
                "OK".into()
            }
            p if p.starts_with("z0,") => {
                set.lock().unwrap().retain(|&b| b != hex(&p[3..]));
                "OK".into()
            }
            "vCont;t:1" => "T05thread:1;".into(),
            _ => "OK".into(),
        };
        if rsp::send(&mut sock, &reply).is_err() {
            return;
        }
    }
}

struct Client {
    tx: Sender<Msg>,
    rx: Receiver<Value>,
    session: std::thread::JoinHandle<()>,
    /// Breakpoints the stub holds.
    set: Arc<Mutex<Vec<u32>>>,
    path: String,
}

impl Client {
    /// A session stopped at `start`.
    fn start(name: &str, stop_at: Option<u32>) -> Self {
        let dir = std::env::temp_dir().join(format!("m68k-dap-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.s").to_string_lossy().into_owned();
        let assemble = |origin: u32, overrides: &[(m68k_asm::directives::SectionKind, u32)]| {
            let mut asm = Assembler::new(origin);
            for (kind, at) in overrides {
                asm.sections.set_origin_override(kind.clone(), *at);
            }
            asm.assemble(SOURCE)?;
            Ok(asm)
        };
        let base = assemble(0, &[]).unwrap();
        let line_of = |n: usize| Some((path.clone(), n as u32));
        let exe = generate_relocatable_hunk_exe(&base, Some(&line_of), assemble).unwrap();
        std::fs::write(dir.join("prog"), &exe).unwrap();
        let hunks = m68k_core::amiga_hunk::read_hunk_executable(&exe, 0).unwrap();
        let code = hunks.sections[0].data.clone();
        let set = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = set.clone();
        std::thread::spawn(move || stub(listener, code, held, stop_at));
        let (tx, session_rx) = channel();
        let (out, rx) = channel();
        let session = Session::new(Out(out, Vec::new()), tx.clone(), session_rx);
        let session = std::thread::spawn(move || session.run());
        let c = Client {
            tx,
            rx,
            session,
            set,
            path,
        };
        c.request("initialize", json!({}));
        let program = dir.join("prog");
        c.request(
            "launch",
            json!({ "program": program, "serverPort": port, "stopOnEntry": true }),
        );
        c.request("configurationDone", json!({}));
        assert_eq!(c.stopped(), "entry");
        std::fs::remove_dir_all(&dir).ok();
        c
    }

    fn send(&self, command: &str, arguments: Value) {
        let req =
            json!({ "seq": 1, "type": "request", "command": command, "arguments": arguments });
        self.tx.send(Msg::Dap(req)).unwrap();
    }

    fn wait(&self, key: &str, name: &str) -> Value {
        loop {
            let msg = self
                .rx
                .recv_timeout(Duration::from_secs(5))
                .expect("no message");
            if msg[key] == name {
                return msg;
            }
        }
    }

    fn request(&self, command: &str, arguments: Value) -> Value {
        self.send(command, arguments);
        self.wait("command", command)
    }

    fn stopped(&self) -> Value {
        self.wait("event", "stopped")["body"]["reason"].clone()
    }

    fn break_on(&self, lines: &[u32]) {
        let lines: Vec<Value> = lines.iter().map(|l| json!({ "line": l })).collect();
        let source = json!({ "path": self.path });
        self.request(
            "setBreakpoints",
            json!({ "source": source, "breakpoints": lines }),
        );
    }

    fn held(&self) -> Vec<u32> {
        self.set.lock().unwrap().clone()
    }
}

#[test]
fn step_over_keeps_the_users_breakpoint_behind_the_call() {
    let c = Client::start("keep", Some(LOAD + 2));
    c.break_on(&[2]);
    c.request("next", json!({}));
    assert_eq!(c.stopped(), "step");
    assert_eq!(c.held(), [LOAD + 2]);
    c.break_on(&[]);
    assert!(c.held().is_empty());
}

#[test]
fn step_over_removes_its_own_breakpoint() {
    let c = Client::start("own", Some(LOAD + 2));
    c.request("next", json!({}));
    assert_eq!(c.stopped(), "step");
    assert!(c.held().is_empty());
}

#[test]
fn breakpoint_inside_the_call_stops_the_step() {
    let c = Client::start("inside", Some(LOAD + 6));
    c.break_on(&[4]);
    c.request("next", json!({}));
    assert_eq!(c.stopped(), "breakpoint");
    assert_eq!(c.held(), [LOAD + 6]);
}

#[test]
fn disconnect_ends_a_step_over_a_call_that_does_not_return() {
    let c = Client::start("hang", None);
    c.request("next", json!({}));
    c.send("disconnect", json!({}));
    for _ in 0..50 {
        if c.session.is_finished() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the adapter ignores disconnect while the call runs");
}

#[test]
fn pause_stops_a_step_over_a_call_that_does_not_return() {
    let c = Client::start("pause", None);
    c.request("next", json!({}));
    c.request("pause", json!({}));
    assert_eq!(c.stopped(), "pause");
}

/// The editor may set and remove breakpoints while a call runs, also where
/// the step is going to stop.
#[test]
fn breakpoints_change_while_a_call_runs() {
    let c = Client::start("change", None);
    c.request("next", json!({}));
    let threads = c.request("threads", json!({}));
    assert_eq!(threads["body"]["threads"][0]["id"], 1);
    c.break_on(&[2, 4]);
    assert_eq!(c.held(), [LOAD + 2, LOAD + 6]);
    c.break_on(&[4]);
    assert_eq!(c.held(), [LOAD + 2, LOAD + 6], "the step still stops there");
    c.request("pause", json!({}));
    assert_eq!(c.stopped(), "pause");
    assert_eq!(c.held(), [LOAD + 6]);
}
