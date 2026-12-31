mod action;
pub mod agent;
mod agent_control;
pub mod bootstrap;
pub mod cli;
pub mod config;
pub mod context;
mod fileutil;
pub mod gateway;
mod health_probe;
mod launch_args;
pub mod logging;
pub mod paths;
pub mod process_security;
mod random;
mod rotating_log;
pub mod runtime;
mod secret;
pub mod service_enablement;
pub mod ssh_dispatch;
pub mod ssh_filter;
pub mod template;
#[cfg(test)]
mod test_support;

// Tests asserting immediate descriptor release must own the process.
// A concurrent fork keeps even CLOEXEC descriptors open until exec.
#[cfg(test)]
fn isolated_descriptor_test() -> bool {
    const CHILD: &str = "AW_GATEWAY_DESCRIPTOR_TEST";
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env(CHILD, name)
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}
mod unix_account;
mod unix_priv;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
