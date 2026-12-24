//! 跑真正的二进制：参数、环境变量、退出码与日志这些，只有整个程序跑起来才验证得到。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Output, Stdio};

/// 跑着的代理。断言失败时也要杀掉，别留下一个没人管的进程。
struct Proxy {
    child: Child,
    log: BufReader<ChildStderr>,
    /// 到目前为止读到的日志。
    seen: String,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proxy {
    fn start(mut command: Command) -> Self {
        let mut child = command.spawn().unwrap();
        let log = BufReader::new(child.stderr.take().unwrap());
        Self { child, log, seen: String::new() }
    }

    /// 读日志直到出现 `text`，返回那一行。
    fn wait_for(&mut self, text: &str) -> String {
        loop {
            let mut line = String::new();
            assert!(self.log.read_line(&mut line).unwrap() > 0, "没等到 {text:?} 就退出了：{}", self.seen);
            self.seen.push_str(&line);
            if line.contains(text) {
                return line;
            }
        }
    }

    /// 等到监听起来，返回实际地址。
    fn address(&mut self) -> String {
        let line = self.wait_for("listening on ");
        let rest = line.split("listening on ").nth(1).unwrap();
        rest.split_whitespace().next().unwrap().to_owned()
    }
}

fn command(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_aoproxy"));
    c.args(args)
        .env("LC_ALL", "en_US.UTF-8")
        .env_remove("LANGUAGE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in ["AOPROXY_AUTH", "AOPROXY_AUTH_TOKEN", "AOPROXY_UPSTREAM"] {
        c.env_remove(name);
    }
    c
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn status_line(addr: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(b"GET http://127.0.0.1:1/ HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.lines().next().unwrap_or_default().to_owned()
}

/// 一个用完即删的配置文件。
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str, content: &str) -> Self {
        let path = std::env::temp_dir().join(format!("aoproxy_cli_{name}_{}.toml", std::process::id()));
        std::fs::write(&path, content).unwrap();
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 漏掉一项凭据，端口就成了谁都能用的代理，所以两种给法都查。
#[test]
fn ad_hoc_auth_is_enforced() {
    let mut p = Proxy::start(command(&["--listen", "127.0.0.1:0", "--auth", "u:p"]));
    let addr = p.address();
    assert!(status_line(&addr).contains(" 407"), "--auth");
    drop(p);

    let mut c = command(&["--listen", "127.0.0.1:0"]);
    c.env("AOPROXY_AUTH", "u:p");
    let mut p = Proxy::start(c);
    let addr = p.address();
    assert!(status_line(&addr).contains(" 407"), "AOPROXY_AUTH");
}

/// 变量设了却是空的：密钥没读到时就是这样，不能当成不要认证。
#[test]
fn empty_credential_variable_is_refused() {
    let mut c = command(&["--listen", "127.0.0.1:0"]);
    c.env("AOPROXY_AUTH", "");
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("AOPROXY_AUTH"), "{out:?}");
}

#[test]
fn rule_option_starts_only_that_rule_and_hint_hides_the_password() {
    // 端口写 0 就没有接入提示了，取一个真的。
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let f = Scratch::new(
        "rule",
        &format!(
            "[[rules]]\nid='a'\nenabled=true\nmode='forward'\nlisten='127.0.0.1:0'\n\
             [[rules]]\nid='b'\nmode='forward'\nlisten='127.0.0.1:{port}'\n\
             [rules.auth]\nkind='basic'\nusername='u'\npassword='TOPSECRET'\n"
        ),
    );
    let mut p = Proxy::start(command(&["run", "-c", f.path(), "-r", "b"]));
    assert_eq!(p.address(), format!("127.0.0.1:{port}"));
    p.wait_for("1 rule(s) running");
    assert!(p.seen.contains("HTTPS_PROXY=") && !p.seen.contains("TOPSECRET"), "{}", p.seen);
}

/// 写坏的规则只影响它自己：没启用的不碍事，启用了的报错，其余照常运行。
/// `config check` 则要把问题一次报全。
#[test]
fn broken_rules_do_not_stop_the_others() {
    let f = Scratch::new(
        "broken",
        "[[rules]]\nid='draft'\nmode='reverse'\nlisten='127.0.0.1:0'\n\
         [[rules]]\nid='bad'\nenabled=true\nmode='reverse'\nlisten='127.0.0.1:0'\ntarget='nonsense'\n\
         [[rules]]\nid='good'\nenabled=true\nmode='forward'\nlisten='127.0.0.1:0'\n",
    );
    let mut p = Proxy::start(command(&["-c", f.path()]));
    p.wait_for("1 rule(s) running");
    assert!(p.seen.contains("[bad] failed to start") && !p.seen.contains("draft"), "{}", p.seen);

    let out = command(&["config", "check", "-c", f.path()]).output().unwrap();
    assert!(!out.status.success());
    let text = stderr(&out);
    assert!(text.contains("draft") && text.contains("bad") && !text.contains("good"), "{text}");
}

#[test]
fn unknown_rule_lists_the_known_ones() {
    let f = Scratch::new("unknown", "[[rules]]\nid='claude'\nmode='forward'\nlisten='127.0.0.1:0'\n");
    let out = command(&["-c", f.path(), "-r", "cluade"]).output().unwrap();
    assert!(!out.status.success());
    let text = stderr(&out);
    assert!(text.contains("cluade") && text.contains("claude"), "{text}");
}

/// systemd 看的是退出码；`--quiet` 时也得说明为什么什么都没跑起来。
#[test]
fn nothing_running_is_a_failure_with_a_reason() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let out = command(&["--listen", &addr, "--quiet"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(&addr), "{out:?}");
    assert!(out.stdout.is_empty(), "日志与报错应走标准错误");
}

#[test]
fn config_init_never_overwrites() {
    let f = Scratch::new("init", "# mine\n");
    let out = command(&["config", "init", "-c", f.path()]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(&f.0).unwrap(), "# mine\n");
}

/// 收到终止信号后，正在传的响应要传完，进程才退出。
#[cfg(unix)]
#[test]
fn shutdown_waits_for_the_response_in_flight() {
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = format!("http://{}", origin.local_addr().unwrap());
    let mut p = Proxy::start(command(&["--listen", "127.0.0.1:0", "--mode", "reverse", "--target", &target]));
    let addr = p.address();
    p.wait_for("1 rule(s) running");

    let mut client = TcpStream::connect(&addr).unwrap();
    client.write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
    let (mut server, _) = origin.accept().unwrap();
    let _ = server.read(&mut [0u8; 1024]).unwrap();
    server.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\nhalf").unwrap();
    let mut buf = [0u8; 1024];
    let mut got = Vec::new();
    while !got.ends_with(b"half") {
        let n = client.read(&mut buf).unwrap();
        assert!(n > 0);
        got.extend_from_slice(&buf[..n]);
    }

    let pid = p.child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    p.wait_for("waiting up to");
    assert!(TcpStream::connect(&addr).is_err(), "停下之后不该再接新连接");
    assert!(p.child.try_wait().unwrap().is_none(), "响应还没传完就退出了");
    server.write_all(b"rest").unwrap();
    got.clear();
    client.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"rest");
    assert!(p.child.wait().unwrap().success());
}
