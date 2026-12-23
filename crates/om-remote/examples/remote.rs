//! Test tool: act as a paired device from a terminal.
//!
//!   remote <key folder> <address> pair <name>
//!   remote <key folder> <address> <host fingerprint> status|sleep|off|restart|lock|screens-off|extend|pc-only
//!   remote <key folder> <address> <host fingerprint> hold    (stay connected until cut off)

use om_net::Identity;
use om_proto::{DisplayMode, HostCommand as C};
use om_remote::fleet::Target;
use om_remote::{pair, Remote};

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [dir, address, what, arg] = &a[..] else { panic!("see the source for usage") };
    let id = Identity::load_or_generate(dir.as_ref(), Identity::CLIENT).unwrap();
    println!("device {}", id.fingerprint());
    let mut to = Target { address: Some(address.clone()), ..Default::default() };
    if what == "pair" {
        println!("{:?}", pair(&id, &to, arg, |c| println!("code {c}")).await);
        return;
    }
    to.fingerprint = Some(what.clone());
    let mut r = match Remote::open(&id, &to, true, false).await {
        Ok(r) => r,
        Err(e) => return println!("refused: {e:?}"),
    };
    println!("{:?}", r.status);
    let cmd = match arg.as_str() {
        "status" => return,
        "hold" => {
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            C::Lock
        }
        "sleep" => C::Sleep,
        "off" => C::Shutdown { force: false },
        "restart" => C::Restart { force: false },
        "lock" => C::Lock,
        "screens-off" => C::ScreensOff,
        "extend" => C::Display(DisplayMode::Extend),
        "pc-only" => C::Display(DisplayMode::PcOnly),
        o => panic!("unknown command {o}"),
    };
    println!("{cmd:?}: {:?}", r.command(cmd).await);
}
