//! 单实例守卫。
//!
//! 第二次启动不再开新窗口，而是把已在运行的那个唤到前台然后自己退出。
//!
//! 做法是抢占一个回环端口：抢到即首实例；抢不到就连上去，对方报出的招呼语对得上，
//! 才算是同一个用户的 AOProxy 在跑。端口也可能被不相干的程序或另一个用户的 AOProxy
//! 占着，那就换下一个备用端口——不能因此让程序打不开，更不能去唤别人的窗口。
//!
//! 为什么不用文件锁：Windows 上进程被强杀后锁文件会留下，下次启动得先判断
//! 里面的 PID 是否还活着，而读 PID、查进程、处理 PID 复用是一串平台分支。
//! 端口由内核在进程结束时无条件回收，没有残留状态要清理。
//!
//! 端口只在回环地址上，所以不经过防火墙提示（那只针对 `0.0.0.0` 的监听），
//! 也不会被外部访问到。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

/// 守卫端口与备用端口。选在动态端口区间的高位，避开常见服务。
/// 第一个不能改：新旧版本同时装在一台机器上时要靠它认出彼此。
const PORTS: [u16; 3] = [49517, 49518, 49519];

/// 握手每一步的时限。对方就在本机，正常情况下是微秒级；
/// 给上限是防止端口被别的程序占着却不理人，把启动卡死。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);

/// 第二个实例对首实例说的话：请显示窗口，或只是来看看。
const SHOW: u8 = b's';
const QUIET: u8 = b'q';

/// 抢锁结果。
pub enum Acquire {
    /// 本进程是首实例，附带「有人想唤起窗口」的通知接收端。
    Primary(Receiver<()>),
    /// 已有实例在跑，本进程应当退出。
    Secondary,
}

/// 抢占单实例锁。`show` 为真时请已在跑的实例显示窗口；开机自启拉起来的不该弹窗，传假。
pub fn acquire(show: bool) -> Acquire {
    acquire_on(&PORTS, &greeting(), show)
}

/// 招呼语：程序名加上用户标识。标识取自配置目录的路径，同一台机器上各用户不同。
/// 路径本身不发出去，只发它的 FNV-1a 散列。
fn greeting() -> String {
    let dir = aoproxy_core::config::config_path().unwrap_or_default();
    let hash = dir
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("AOProxy {hash:016x}\n")
}

fn acquire_on(ports: &[u16], greeting: &str, show: bool) -> Acquire {
    let mut bound = Vec::new();
    for (index, port) in ports.iter().enumerate() {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, *port);
        match TcpListener::bind(addr) {
            // 抢到了也接着看完备用端口：首实例可能因为当时第一个被占而落在后面。
            Ok(listener) => bound.push(listener),
            // 没有招呼语的旧版本只用第一个端口。
            Err(_) if is_primary(addr, greeting, show, index == 0) => return Acquire::Secondary,
            Err(_) => {}
        }
    }
    let (tx, rx) = channel();
    // 一个都没抢到也照常启动，只是再启动一次时认不出来。
    if let Some(listener) = bound.into_iter().next() {
        spawn_accept_loop(listener, tx, greeting.to_owned());
    }
    Acquire::Primary(rx)
}

/// 首实例的 accept 循环。
fn spawn_accept_loop(listener: TcpListener, tx: Sender<()>, greeting: String) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // 单次 accept 失败（如描述符用尽）不该让守卫罢工；歇一下再来，
                // 否则错误持续期间会占满一个核。
                std::thread::sleep(HANDSHAKE_TIMEOUT);
                continue;
            };
            // 各用一个线程：连上来却不说话的程序会一直占到时限，期间第二个实例等不到
            // 招呼语，就会以为没有别的 AOProxy 在跑。
            let (tx, greeting) = (tx.clone(), greeting.clone());
            let _ = std::thread::Builder::new().spawn(move || answer(stream, &tx, &greeting));
        }
    });
}

/// 向连上来的一方报出招呼语，听它要不要显示窗口。
fn answer(mut stream: TcpStream, tx: &Sender<()>, greeting: &str) {
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.write_all(greeting.as_bytes());
    let mut word = [QUIET];
    // 什么都不说的（端口扫描）不理会。旧版本的第二个实例不看招呼语，
    // 上来就写一个换行，也当作要显示窗口。
    if stream.read_exact(&mut word).is_ok() && word[0] != QUIET {
        let _ = tx.send(());
    }
}

/// 占着 `addr` 的是不是本用户的 AOProxy。是的话把 `show` 的意思转达过去。
///
/// `legacy` 为真时，一声不吭就关掉连接的也算：没有招呼语的旧版本就是这样，
/// 它已经把窗口显示出来了。
fn is_primary(addr: SocketAddrV4, greeting: &str, show: bool, legacy: bool) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr.into(), HANDSHAKE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let mut seen = Vec::new();
    let mut chunk = [0u8; 64];
    while seen.len() < greeting.len() {
        match stream.read(&mut chunk) {
            Ok(0) => return legacy && seen.is_empty(),
            Ok(n) => seen.extend_from_slice(&chunk[..n]),
            Err(_) => return false,
        }
    }
    if seen != greeting.as_bytes() {
        return false;
    }
    let _ = stream.write_all(&[if show { SHOW } else { QUIET }]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free_ports() -> [u16; 2] {
        let a = TcpListener::bind("127.0.0.1:0").unwrap();
        let b = TcpListener::bind("127.0.0.1:0").unwrap();
        [a, b].map(|l| l.local_addr().unwrap().port())
    }

    fn primary(acquired: Acquire) -> Receiver<()> {
        match acquired {
            Acquire::Primary(rx) => rx,
            Acquire::Secondary => panic!("应为首实例"),
        }
    }

    #[test]
    fn second_launch_shows_the_first_unless_quiet() {
        let ports = free_ports();
        let rx = primary(acquire_on(&ports, "me\n", true));
        assert!(matches!(acquire_on(&ports, "me\n", false), Acquire::Secondary));
        assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
        assert!(matches!(acquire_on(&ports, "me\n", true), Acquire::Secondary));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    /// 端口被不相干的程序占着，程序仍要能打开，且守卫照样有效。
    #[test]
    fn foreign_listener_does_not_block_launch() {
        let foreign = TcpListener::bind("127.0.0.1:0").unwrap();
        let ports = [foreign.local_addr().unwrap().port(), free_ports()[0]];
        let _rx = primary(acquire_on(&ports, "me\n", true));
        assert!(matches!(acquire_on(&ports, "me\n", true), Acquire::Secondary));
    }

    /// 有程序连着守卫端口不说话时，第二个实例照样要认得出首实例。
    #[test]
    fn silent_connections_do_not_hide_the_first_instance() {
        let ports = free_ports();
        let _rx = primary(acquire_on(&ports, "me\n", true));
        let _silent: Vec<_> =
            (0..4).map(|_| TcpStream::connect(("127.0.0.1", ports[0])).unwrap()).collect();
        assert!(matches!(acquire_on(&ports, "me\n", true), Acquire::Secondary));
    }

    #[test]
    fn other_users_instance_is_left_alone() {
        let ports = free_ports();
        let theirs = primary(acquire_on(&ports[..1], "them\n", true));
        let _mine = primary(acquire_on(&ports, "me\n", true));
        assert!(theirs.recv_timeout(Duration::from_millis(800)).is_err());
    }
}
