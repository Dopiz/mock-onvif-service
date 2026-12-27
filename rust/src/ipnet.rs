//! Per-camera LAN IPs (Linux only, needs `NET_ADMIN`).
//!
//! Two sources, same interface:
//!
//! - **alias**: secondary addresses on an existing NIC (`ip addr add`). Works
//!   on any NIC, including Wi-Fi and VMs whose virtual switch rejects foreign
//!   MACs. All IPs share the host's MAC. Static pool only.
//! - **macvlan**: one `cam_<id8>` sub-interface per IP with its own MAC.
//!   Static pool or DHCP.
//!
//! An IP is held under a *key*: a camera id, or the shared id of a batch whose
//! cameras all sit behind one IP.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command;

use crate::config::{CameraIpConfig, IpSource};
use crate::error::{Result, ServiceError};
use crate::util::short;

const CMD_TIMEOUT: Duration = Duration::from_secs(10);
const DHCP_TIMEOUT: Duration = Duration::from_secs(15);

fn net_err(msg: impl Into<String>) -> ServiceError {
    ServiceError::Network(msg.into())
}

/// Output of one system command.
#[derive(Debug, Clone, Default)]
pub struct CmdOutput {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    fn message(&self) -> String {
        let err = self.stderr.trim();
        if err.is_empty() { self.stdout.trim().to_string() } else { err.to_string() }
    }
}

/// Runs system commands. `Scripted` records and fakes them so the logic can
/// be exercised without root.
#[derive(Clone)]
pub enum Runner {
    System,
    Scripted(Scripted),
}

/// Fake command runner: records every command line and answers from a list
/// of `(command prefix, output)` replies (default: success, no output).
#[derive(Clone, Default)]
pub struct Scripted {
    calls: Arc<Mutex<Vec<String>>>,
    replies: Arc<Mutex<Vec<(String, CmdOutput)>>>,
}

impl Scripted {
    pub fn reply(&self, prefix: &str, ok: bool, stdout: &str, stderr: &str) {
        self.replies.lock().unwrap().push((
            prefix.to_string(),
            CmdOutput { ok, stdout: stdout.into(), stderr: stderr.into() },
        ));
    }

    pub fn clear_replies(&self) {
        self.replies.lock().unwrap().clear();
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn run(&self, argv: &[&str]) -> CmdOutput {
        let line = argv.join(" ");
        self.calls.lock().unwrap().push(line.clone());
        let replies = self.replies.lock().unwrap();
        replies
            .iter()
            .find(|(prefix, _)| line.starts_with(prefix))
            .map(|(_, out)| out.clone())
            .unwrap_or(CmdOutput { ok: true, ..Default::default() })
    }
}

impl Runner {
    async fn run(&self, argv: &[&str], timeout: Duration) -> CmdOutput {
        if let Runner::Scripted(s) = self {
            return s.run(argv);
        }
        let fut = Command::new(argv[0]).args(&argv[1..]).kill_on_drop(true).output();
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(out)) => CmdOutput {
                ok: out.status.success(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Ok(Err(e)) => CmdOutput { ok: false, stderr: format!("{}: {e}", argv[0]), ..Default::default() },
            Err(_) => CmdOutput {
                ok: false,
                stderr: format!("{} timed out after {}s", argv[0], timeout.as_secs()),
                ..Default::default()
            },
        }
    }
}

/// Static IPv4 pool.
struct IpPool {
    start: u32,
    end: u32,
    allocated: Mutex<HashSet<Ipv4Addr>>,
}

impl IpPool {
    fn new(start: &str, end: &str) -> Result<Self> {
        let parse = |s: &str| {
            s.parse::<Ipv4Addr>().map(u32::from).map_err(|_| net_err(format!("invalid IP address: {s}")))
        };
        let (start, end) = (parse(start)?, parse(end)?);
        if start > end {
            return Err(net_err("camera IP range start is after its end"));
        }
        Ok(IpPool { start, end, allocated: Mutex::new(HashSet::new()) })
    }

    fn set(&self) -> std::sync::MutexGuard<'_, HashSet<Ipv4Addr>> {
        self.allocated.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn allocate(&self) -> Result<Ipv4Addr> {
        let mut set = self.set();
        (self.start..=self.end)
            .map(Ipv4Addr::from)
            .find(|ip| !set.contains(ip))
            .inspect(|ip| {
                set.insert(*ip);
            })
            .ok_or_else(|| net_err("No available IPs in the camera IP range"))
    }

    fn mark_used(&self, ip: Ipv4Addr) {
        self.set().insert(ip);
    }

    fn release(&self, ip: Ipv4Addr) {
        self.set().remove(&ip);
    }
}

fn prefix_len(subnet: &str) -> Result<u8> {
    subnet
        .split_once('/')
        .and_then(|(_, p)| p.parse::<u8>().ok())
        .filter(|p| *p <= 32)
        .ok_or_else(|| net_err(format!("invalid subnet (expected a.b.c.d/len): {subnet}")))
}

pub struct IpProvider {
    source: IpSource,
    iface: String,
    dhcp: bool,
    prefix: u8,
    pool: Option<IpPool>,
    /// key -> IP currently held (alias mode needs it for cleanup).
    held: Mutex<BTreeMap<String, String>>,
    runner: Runner,
}

impl IpProvider {
    /// Build the provider for the configured source, or `None` when
    /// per-camera IPs are disabled.
    pub async fn from_config(cfg: &CameraIpConfig) -> Result<Option<Self>> {
        if cfg.source == IpSource::None {
            return Ok(None);
        }
        Self::with_runner(cfg, Runner::System).await.map(Some)
    }

    pub async fn with_runner(cfg: &CameraIpConfig, runner: Runner) -> Result<Self> {
        let iface = resolve_parent_iface(&runner, cfg).await?;
        let (prefix, pool) = if cfg.dhcp {
            (0, None)
        } else {
            (prefix_len(&cfg.subnet)?, Some(IpPool::new(&cfg.ip_start, &cfg.ip_end)?))
        };
        let source_name = if cfg.source == IpSource::Alias { "alias" } else { "macvlan" };
        if cfg.dhcp {
            tracing::info!("Camera IPs: {source_name} on {iface} (DHCP)");
        } else {
            tracing::info!(
                "Camera IPs: {source_name} on {iface}, range {}-{} /{prefix}",
                cfg.ip_start,
                cfg.ip_end
            );
        }
        Ok(IpProvider {
            source: cfg.source,
            iface,
            dhcp: cfg.dhcp,
            prefix,
            pool,
            held: Mutex::new(BTreeMap::new()),
            runner,
        })
    }

    pub fn source(&self) -> IpSource {
        self.source
    }

    fn macvlan_iface(key: &str) -> String {
        format!("cam_{}", short(key))
    }

    async fn run(&self, argv: &[&str]) -> Result<CmdOutput> {
        let out = self.runner.run(argv, CMD_TIMEOUT).await;
        if out.ok { Ok(out) } else { Err(net_err(out.message())) }
    }

    fn remember(&self, key: &str, ip: &str) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string(), ip.to_string());
    }

    fn forget(&self, key: &str) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }

    fn pool(&self) -> Result<&IpPool> {
        self.pool.as_ref().ok_or_else(|| net_err("no static IP pool configured"))
    }

    /// Obtain a new IP for `key` and bring it up.
    pub async fn acquire(&self, key: &str) -> Result<String> {
        let ip = match self.source {
            IpSource::Alias => self.alias_acquire().await?,
            IpSource::Macvlan => self.macvlan_up(key, None).await?,
            IpSource::None => return Err(net_err("per-camera IPs are disabled")),
        };
        self.remember(key, &ip);
        Ok(ip)
    }

    /// Bring a previously assigned IP back up (on startup). With DHCP the
    /// router may hand out a different address; the returned IP is the one
    /// actually in use.
    pub async fn restore(&self, key: &str, ip: &str) -> Result<String> {
        let ip = match self.source {
            IpSource::Alias => {
                let addr: Ipv4Addr = ip.parse().map_err(|_| net_err(format!("invalid IP address: {ip}")))?;
                self.pool()?.mark_used(addr);
                // "File exists": the address survived a crash and is still ours.
                if let Err(e) = self.alias_add(addr).await {
                    if !is_exists_error(&e) {
                        self.pool()?.release(addr);
                        return Err(net_err(format!("Failed to restore IP {ip} on {}: {e}", self.iface)));
                    }
                }
                ip.to_string()
            }
            IpSource::Macvlan => self.macvlan_up(key, Some(ip)).await?,
            IpSource::None => return Err(net_err("per-camera IPs are disabled")),
        };
        self.remember(key, &ip);
        Ok(ip)
    }

    /// Take the IP down and return it to the pool. Never fails: a leftover
    /// address is logged and cleaned up on the next start.
    pub async fn release(&self, key: &str, ip: &str) {
        match self.source {
            IpSource::Alias => {
                let cidr = format!("{ip}/{}", self.prefix);
                if let Err(e) = self.run(&["ip", "addr", "del", &cidr, "dev", &self.iface]).await {
                    tracing::warn!("Failed to remove {cidr} from {}: {e}", self.iface);
                }
            }
            IpSource::Macvlan => {
                let iface = Self::macvlan_iface(key);
                if self.dhcp {
                    let _ = self.runner.run(&["dhclient", "-r", &iface], CMD_TIMEOUT).await;
                }
                match self.run(&["ip", "link", "del", &iface]).await {
                    Ok(_) => tracing::info!("Deleted macvlan interface {iface}"),
                    Err(e) => tracing::warn!("Failed to delete macvlan interface {iface}: {e}"),
                }
            }
            IpSource::None => {}
        }
        if let (Some(pool), Ok(addr)) = (&self.pool, ip.parse()) {
            pool.release(addr);
        }
        self.forget(key);
    }

    /// Take down every IP this process brought up (shutdown).
    pub async fn cleanup_all(&self) {
        let held: Vec<(String, String)> = self
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, ip) in held {
            self.release(&key, &ip).await;
        }
    }

    // ── alias ──────────────────────────────────────────────────────────────
    async fn alias_add(&self, ip: Ipv4Addr) -> Result<()> {
        let cidr = format!("{ip}/{}", self.prefix);
        self.run(&["ip", "addr", "add", &cidr, "dev", &self.iface]).await.map(|_| ())
    }

    async fn alias_acquire(&self) -> Result<String> {
        let pool = self.pool()?;
        loop {
            let ip = pool.allocate()?;
            match self.alias_add(ip).await {
                Ok(()) => {
                    tracing::info!("Added IP {ip} to {}", self.iface);
                    return Ok(ip.to_string());
                }
                // Already on the NIC but not ours (e.g. the host's own
                // address inside the range): leave it marked used, try next.
                Err(e) if is_exists_error(&e) => {
                    tracing::warn!("IP {ip} is already assigned on {}; skipping it", self.iface);
                }
                Err(e) => {
                    pool.release(ip);
                    return Err(net_err(format!("Failed to add IP {ip} to {}: {e}", self.iface)));
                }
            }
        }
    }

    // ── macvlan ────────────────────────────────────────────────────────────
    /// Create the sub-interface for `key` and give it an address:
    /// `fixed_ip` when restoring a static camera, otherwise DHCP or the pool.
    async fn macvlan_up(&self, key: &str, fixed_ip: Option<&str>) -> Result<String> {
        let iface = Self::macvlan_iface(key);
        // Remove a stale interface left by a crash.
        let _ = self.runner.run(&["ip", "link", "del", &iface], CMD_TIMEOUT).await;

        let mut pooled: Option<Ipv4Addr> = None;
        let result: Result<String> = async {
            self.run(&["ip", "link", "add", &iface, "link", &self.iface, "type", "macvlan", "mode", "bridge"])
                .await?;
            self.run(&["ip", "link", "set", &iface, "up"]).await?;
            if self.dhcp {
                return self.dhcp_request(&iface).await;
            }
            let addr = match fixed_ip {
                Some(ip) => {
                    let addr = ip.parse().map_err(|_| net_err(format!("invalid IP address: {ip}")))?;
                    self.pool()?.mark_used(addr);
                    addr
                }
                None => self.pool()?.allocate()?,
            };
            pooled = Some(addr);
            let cidr = format!("{addr}/{}", self.prefix);
            self.run(&["ip", "addr", "add", &cidr, "dev", &iface]).await?;
            Ok(addr.to_string())
        }
        .await;

        match result {
            Ok(ip) => {
                tracing::info!("Macvlan interface {iface} up with IP {ip}");
                Ok(ip)
            }
            Err(e) => {
                let _ = self.runner.run(&["ip", "link", "del", &iface], CMD_TIMEOUT).await;
                if let (Some(pool), Some(addr)) = (&self.pool, pooled) {
                    pool.release(addr);
                }
                Err(net_err(format!("Failed to set up macvlan interface {iface}: {e}")))
            }
        }
    }

    async fn dhcp_request(&self, iface: &str) -> Result<String> {
        let out = self.runner.run(&["dhclient", "-1", "-v", iface], DHCP_TIMEOUT).await;
        if !out.ok {
            return Err(net_err(format!("dhclient failed on {iface}: {}", out.message())));
        }
        let out = self.run(&["ip", "-4", "addr", "show", iface]).await?;
        parse_inet(&out.stdout).ok_or_else(|| net_err(format!("No IPv4 address found on interface {iface}")))
    }
}

fn is_exists_error(e: &ServiceError) -> bool {
    let msg = e.to_string();
    msg.contains("File exists") || msg.contains("already assigned")
}

/// First IPv4 address in `ip -4 addr show <iface>` output.
fn parse_inet(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("inet "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|cidr| cidr.split('/').next())
        .map(String::from)
}

/// Interface that carries the default route.
async fn default_route_iface(runner: &Runner) -> Option<String> {
    let out = runner.run(&["ip", "route", "show", "default"], CMD_TIMEOUT).await;
    out.stdout.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        parts.find(|p| *p == "dev")?;
        parts.next().map(String::from)
    })
}

/// Pick the NIC that camera IPs are attached to.
///
/// - alias: the configured NIC, else the default-route NIC.
/// - macvlan: the configured NIC (default `eth1`, the second NIC of the
///   Docker macvlan overlay); when it does not exist, the first other UP NIC
///   that is not the default-route one, then the default-route NIC.
async fn resolve_parent_iface(runner: &Runner, cfg: &CameraIpConfig) -> Result<String> {
    let exists = |name: String| async move {
        runner.run(&["ip", "link", "show", &name], CMD_TIMEOUT).await.ok.then_some(name)
    };

    if cfg.source == IpSource::Alias {
        if let Some(name) = &cfg.iface {
            return exists(name.clone())
                .await
                .ok_or_else(|| net_err(format!("CAMERA_IP_IFACE '{name}' does not exist")));
        }
        return default_route_iface(runner).await.ok_or_else(|| {
            net_err("Cannot detect the network interface; set CAMERA_IP_IFACE")
        });
    }

    let configured = cfg.iface.clone().unwrap_or_else(|| "eth1".to_string());
    if let Some(name) = exists(configured.clone()).await {
        return Ok(name);
    }
    tracing::warn!("Camera IP interface '{configured}' not found, auto-detecting");
    let default_iface = default_route_iface(runner).await;
    let links = runner.run(&["ip", "link", "show", "up"], CMD_TIMEOUT).await;
    let candidate = links.stdout.lines().filter(|l| l.contains(": <")).find_map(|line| {
        let name = line.split(':').nth(1)?.trim().split('@').next()?.to_string();
        let skip = Some(&name) == default_iface.as_ref()
            || ["lo", "docker", "br-", "veth", "virbr", "cam_"].iter().any(|p| name.starts_with(p));
        (!skip).then_some(name)
    });
    candidate.or(default_iface).ok_or_else(|| {
        net_err(format!(
            "Cannot find a parent interface: '{configured}' is missing and auto-detection failed. \
             Set CAMERA_IP_IFACE."
        ))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn fake() -> (Scripted, Runner) {
        let s = Scripted::default();
        (s.clone(), Runner::Scripted(s))
    }

    pub(crate) fn cfg(source: IpSource) -> CameraIpConfig {
        CameraIpConfig {
            source,
            iface: Some("ens3".into()),
            dhcp: false,
            subnet: "192.168.1.0/24".into(),
            ip_start: "192.168.1.201".into(),
            ip_end: "192.168.1.203".into(),
            onvif_port: 80,
        }
    }

    #[test]
    fn pool_allocates_in_order_and_exhausts() {
        let pool = IpPool::new("10.0.0.254", "10.0.1.1").unwrap();
        let ips: Vec<String> = (0..4).map(|_| pool.allocate().unwrap().to_string()).collect();
        assert_eq!(ips, ["10.0.0.254", "10.0.0.255", "10.0.1.0", "10.0.1.1"]);
        assert!(pool.allocate().is_err());
        pool.release("10.0.0.255".parse().unwrap());
        assert_eq!(pool.allocate().unwrap().to_string(), "10.0.0.255");
        assert!(IpPool::new("10.0.0.9", "10.0.0.1").is_err());
        assert!(IpPool::new("nope", "10.0.0.1").is_err());
    }

    #[test]
    fn parses_prefix_and_inet() {
        assert_eq!(prefix_len("192.168.0.0/24").unwrap(), 24);
        assert!(prefix_len("192.168.0.0").is_err());
        assert!(prefix_len("192.168.0.0/40").is_err());
        let out = "3: cam_ab@eth1: <UP>\n    inet 192.168.0.57/24 brd 192.168.0.255 scope global cam_ab\n";
        assert_eq!(parse_inet(out).as_deref(), Some("192.168.0.57"));
        assert_eq!(parse_inet("nothing"), None);
    }

    #[tokio::test]
    async fn alias_acquire_release() {
        let (runner, r) = fake();
        let p = IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.unwrap();
        runner.clear_calls();
        assert_eq!(p.acquire("cam-a").await.unwrap(), "192.168.1.201");
        assert_eq!(p.acquire("cam-b").await.unwrap(), "192.168.1.202");
        p.release("cam-a", "192.168.1.201").await;
        assert_eq!(
            runner.calls(),
            [
                "ip addr add 192.168.1.201/24 dev ens3",
                "ip addr add 192.168.1.202/24 dev ens3",
                "ip addr del 192.168.1.201/24 dev ens3",
            ]
        );
        // Released address is reused.
        assert_eq!(p.acquire("cam-c").await.unwrap(), "192.168.1.201");
    }

    #[tokio::test]
    async fn alias_skips_addresses_already_on_the_nic() {
        let (runner, r) = fake();
        runner.reply("ip addr add 192.168.1.201/24", false, "", "RTNETLINK answers: File exists");
        let p = IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.unwrap();
        assert_eq!(p.acquire("cam-a").await.unwrap(), "192.168.1.202");
        // The foreign address is never handed out, and never deleted.
        assert_eq!(p.acquire("cam-b").await.unwrap(), "192.168.1.203");
        assert!(p.acquire("cam-c").await.is_err());
        p.cleanup_all().await;
        assert!(!runner.calls().iter().any(|c| c.contains("del 192.168.1.201")));
    }

    #[tokio::test]
    async fn alias_failure_returns_ip_to_pool() {
        let (runner, r) = fake();
        runner.reply("ip addr add", false, "", "RTNETLINK answers: Operation not permitted");
        let p = IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.unwrap();
        let err = p.acquire("cam-a").await.unwrap_err();
        assert!(err.to_string().contains("Operation not permitted"));
        runner.clear_replies();
        assert_eq!(p.acquire("cam-a").await.unwrap(), "192.168.1.201");
    }

    #[tokio::test]
    async fn alias_restore_tolerates_existing_address() {
        let (runner, r) = fake();
        runner.reply("ip addr add 192.168.1.202/24", false, "", "RTNETLINK answers: File exists");
        let p = IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.unwrap();
        assert_eq!(p.restore("cam-a", "192.168.1.202").await.unwrap(), "192.168.1.202");
        // Restored addresses are not handed out again.
        assert_eq!(p.acquire("cam-b").await.unwrap(), "192.168.1.201");
        assert_eq!(p.acquire("cam-c").await.unwrap(), "192.168.1.203");
    }

    #[tokio::test]
    async fn alias_cleanup_removes_only_held_addresses() {
        let (runner, r) = fake();
        let p = IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.unwrap();
        p.acquire("cam-a").await.unwrap();
        p.acquire("cam-b").await.unwrap();
        p.release("cam-a", "192.168.1.201").await;
        runner.clear_calls();
        p.cleanup_all().await;
        assert_eq!(runner.calls(), ["ip addr del 192.168.1.202/24 dev ens3"]);
    }

    #[tokio::test]
    async fn alias_interface_defaults_to_default_route() {
        let (runner, r) = fake();
        runner.reply("ip route show default", true, "default via 10.0.0.1 dev enp1s0 proto dhcp\n", "");
        let mut c = cfg(IpSource::Alias);
        c.iface = None;
        let p = IpProvider::with_runner(&c, r.clone()).await.unwrap();
        assert_eq!(p.iface, "enp1s0");
    }

    #[tokio::test]
    async fn alias_missing_interface_is_an_error() {
        let (runner, r) = fake();
        runner.reply("ip link show ens3", false, "", "Device \"ens3\" does not exist.");
        assert!(IpProvider::with_runner(&cfg(IpSource::Alias), r.clone()).await.is_err());
    }

    #[tokio::test]
    async fn macvlan_static_lifecycle() {
        let (runner, r) = fake();
        let p = IpProvider::with_runner(&cfg(IpSource::Macvlan), r.clone()).await.unwrap();
        runner.clear_calls();
        let ip = p.acquire("8c058bc4-0000-4000-8000-000000000001").await.unwrap();
        assert_eq!(ip, "192.168.1.201");
        assert_eq!(
            runner.calls(),
            [
                "ip link del cam_8c058bc4",
                "ip link add cam_8c058bc4 link ens3 type macvlan mode bridge",
                "ip link set cam_8c058bc4 up",
                "ip addr add 192.168.1.201/24 dev cam_8c058bc4",
            ]
        );
        runner.clear_calls();
        p.release("8c058bc4-0000-4000-8000-000000000001", &ip).await;
        assert_eq!(runner.calls(), ["ip link del cam_8c058bc4"]);
        assert_eq!(p.acquire("other-key").await.unwrap(), "192.168.1.201");
    }

    #[tokio::test]
    async fn macvlan_failure_cleans_up_interface_and_ip() {
        let (runner, r) = fake();
        runner.reply("ip addr add", false, "", "boom");
        let p = IpProvider::with_runner(&cfg(IpSource::Macvlan), r.clone()).await.unwrap();
        runner.clear_calls();
        assert!(p.acquire("aaaaaaaa-1").await.is_err());
        assert_eq!(runner.calls().last().unwrap(), "ip link del cam_aaaaaaaa");
        runner.clear_replies();
        assert_eq!(p.acquire("aaaaaaaa-1").await.unwrap(), "192.168.1.201");
    }

    #[tokio::test]
    async fn macvlan_restore_reuses_static_ip() {
        let (runner, r) = fake();
        let p = IpProvider::with_runner(&cfg(IpSource::Macvlan), r.clone()).await.unwrap();
        assert_eq!(p.restore("bbbbbbbb-1", "192.168.1.202").await.unwrap(), "192.168.1.202");
        assert!(runner.calls().contains(&"ip addr add 192.168.1.202/24 dev cam_bbbbbbbb".to_string()));
        assert_eq!(p.acquire("cccccccc-1").await.unwrap(), "192.168.1.201");
        assert_eq!(p.acquire("dddddddd-1").await.unwrap(), "192.168.1.203");
    }

    #[tokio::test]
    async fn macvlan_dhcp_reads_assigned_address() {
        let (runner, r) = fake();
        runner.reply("ip -4 addr show cam_eeeeeeee", true, "    inet 192.168.1.77/24 scope global\n", "");
        let mut c = cfg(IpSource::Macvlan);
        c.dhcp = true;
        let p = IpProvider::with_runner(&c, r.clone()).await.unwrap();
        runner.clear_calls();
        assert_eq!(p.acquire("eeeeeeee-1").await.unwrap(), "192.168.1.77");
        assert!(runner.calls().contains(&"dhclient -1 -v cam_eeeeeeee".to_string()));
        runner.clear_calls();
        p.release("eeeeeeee-1", "192.168.1.77").await;
        assert_eq!(runner.calls(), ["dhclient -r cam_eeeeeeee", "ip link del cam_eeeeeeee"]);
    }

    #[tokio::test]
    async fn macvlan_parent_auto_detection() {
        let (runner, r) = fake();
        runner.reply("ip link show eth1", false, "", "does not exist");
        runner.reply("ip route show default", true, "default via 172.17.0.1 dev eth0\n", "");
        runner.reply(
            "ip link show up",
            true,
            "1: lo: <LOOPBACK,UP> mtu 65536\n2: eth0@if5: <BROADCAST,UP> mtu 1500\n\
             3: docker0: <UP> mtu 1500\n4: ens9@if7: <BROADCAST,UP> mtu 1500\n",
            "",
        );
        let mut c = cfg(IpSource::Macvlan);
        c.iface = None;
        let p = IpProvider::with_runner(&c, r.clone()).await.unwrap();
        assert_eq!(p.iface, "ens9");
    }
}
