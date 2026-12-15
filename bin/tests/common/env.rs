use std::{
    env, fs,
    process::{Child, Command, Stdio},
    thread,
};

#[derive(Debug)]
pub(crate) struct DhcpServerEnv {
    daemon: Child,
    db: String,
    netns: String,
    veth_cli: String,
    // veth_srv: String,
    // srv_ip: String,
}

impl DhcpServerEnv {
    pub(crate) fn start(
        config: &str,
        db: &str,
        netns: &str,
        veth_cli: &str,
        veth_srv: &str,
        srv_ip: &str,
    ) -> Self {
        require_sudo();
        // Clean up any leftover resources from previous failed tests
        // This is necessary because if start() panics before returning Self,
        // Drop won't run and resources won't be cleaned up
        remove_test_veth_nics(veth_cli);
        remove_test_net_namespace(netns);

        create_test_net_namespace(netns);
        create_test_veth_nics(netns, srv_ip, veth_cli, veth_srv);
        Self {
            daemon: start_dhcp_server(config, netns, db),
            db: db.to_owned(),
            netns: netns.to_owned(),
            veth_cli: veth_cli.to_owned(),
            // veth_srv: veth_srv.to_owned(),
            // srv_ip: srv_ip.to_owned(),
        }
    }
}

impl Drop for DhcpServerEnv {
    fn drop(&mut self) {
        let db = &self.db;
        stop_dhcp_server(&mut self.daemon);
        remove_test_veth_nics(&self.veth_cli);
        remove_test_net_namespace(&self.netns);
        if let Err(err) = fs::remove_file(db) {
            eprintln!("{err:?}");
        }
        if let Err(err) = fs::remove_file(format!("{db}-shm")) {
            eprintln!("{err:?}");
        }
        if let Err(err) = fs::remove_file(format!("{db}-wal")) {
            eprintln!("{err:?}");
        }
    }
}

// `-n`: never prompt. Without cached credentials (e.g. in CI) sudo fails
// immediately, and `require_sudo` explains why.
const SUDO: &str = "sudo -n";

/// The tests create network namespaces and veth pairs, which needs root.
/// Fail with a clear message instead of a sudo error from deep in setup.
fn require_sudo() {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        panic!(
            "these integration tests need root to create network namespaces. \
             Cache sudo credentials and run cargo as yourself: \
             `sudo -v && cargo test -p dora-bin --test basic`. \
             (Running cargo itself under sudo leaves root-owned files in target/.)"
        );
    }
}

fn create_test_net_namespace(netns: &str) {
    // Clean up any existing namespace first (from failed test runs)
    run_cmd_ignore_failure(&format!("{SUDO} ip netns del {netns}"));
    run_cmd(&format!("{SUDO} ip netns add {netns}"));
    // a new namespace's loopback is down; the HTTP API binds to 127.0.0.1
    run_cmd(&format!("{SUDO} ip netns exec {netns} ip link set lo up"));
}

fn remove_test_net_namespace(netns: &str) {
    run_cmd_ignore_failure(&format!("{SUDO} ip netns del {netns}"));
}

fn create_test_veth_nics(netns: &str, srv_ip: &str, veth_cli: &str, veth_srv: &str) {
    // Clean up any existing veth interfaces first (from failed test runs)
    run_cmd_ignore_failure(&format!("{SUDO} ip link del {veth_cli}"));
    run_cmd(&format!(
        "{SUDO} ip link add {veth_cli} type veth peer name {veth_srv}",
    ));
    run_cmd(&format!("{SUDO} ip link set {veth_cli} up"));
    run_cmd(&format!("{SUDO} ip link set {veth_srv} netns {netns}",));
    run_cmd(&format!(
        "{SUDO} ip netns exec {netns} ip link set {veth_srv} up",
    ));
    run_cmd(&format!(
        "{SUDO} ip netns exec {netns} ip addr add {srv_ip}/24 dev {veth_srv}",
    ));
    // TODO: remove this eventually
    run_cmd(&format!(
        "{SUDO} ip addr add 192.168.2.99/24 dev {veth_cli}"
    ));
}

fn remove_test_veth_nics(veth_cli: &str) {
    run_cmd_ignore_failure(&format!("{SUDO} ip link del {veth_cli}"));
}

fn start_dhcp_server(config: &str, netns: &str, db: &str) -> Child {
    let workspace_root = env::var("WORKSPACE_ROOT").unwrap_or_else(|_| "..".to_owned());
    let bin_path = env!("CARGO_BIN_EXE_dora");
    let config_path = format!("{workspace_root}/bin/tests/test_configs/{config}");
    // separate args, not a split string: the paths may contain spaces
    let mut child = Command::new("sudo")
        .args(["-n", "ip", "netns", "exec", netns, bin_path])
        .arg(format!("-d={db}"))
        .arg(format!("--config-path={config_path}"))
        .args(["--threads=2", "--dora-log=debug", "--v4-addr=0.0.0.0:9900"])
        // seems to mess up output formatting
        .stdin(Stdio::null())
        .spawn()
        .expect("Failed to start DHCP server");

    thread::sleep(std::time::Duration::from_secs(1));
    if let Ok(Some(ret)) = child.try_wait() {
        panic!("Failed to start DHCP server {ret:?}");
    }
    child
}

fn stop_dhcp_server(daemon: &mut Child) {
    daemon.kill().expect("Failed to stop DHCP server")
}

/// Run `cmd`, split on spaces. Only for commands built from fixed test values
/// (namespace/veth names, IPs) that contain no spaces.
fn run_cmd(cmd: &str) -> String {
    let cmds: Vec<&str> = cmd.split(' ').collect();
    let output = Command::new(cmds[0])
        .args(&cmds[1..])
        .output()
        .unwrap_or_else(|_| panic!("failed to execute command {cmd}"));
    if !output.status.success() {
        panic!(
            "command failed: {cmd}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    String::from_utf8(output.stdout).expect("Failed to convert file command output to String")
}

fn run_cmd_ignore_failure(cmd: &str) -> String {
    let cmds: Vec<&str> = cmd.split(' ').collect();
    match Command::new(cmds[0]).args(&cmds[1..]).output() {
        Ok(o) => String::from_utf8(o.stdout).unwrap_or_default(),
        Err(e) => {
            eprintln!("Failed to execute command {cmd}: {e}");
            "".to_string()
        }
    }
}
