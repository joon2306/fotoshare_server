//! Booth network selection, Windows firewall check, and DNS-SD advertisement. Ported from `booth_network.py`.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use if_addrs::IfAddr;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

pub const SERVICE: &str = "_fotoshare._tcp.local.";

const PROFILE_CHECK: &str = r#"
param([string]$Address)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$interface = Get-NetIPAddress -AddressFamily IPv4 -IPAddress $Address | Select-Object -First 1
$profile = Get-NetConnectionProfile -InterfaceIndex $interface.InterfaceIndex
Write-Output "PROFILE: $($profile.NetworkCategory) $($profile.Name)"
"#;

const RULE_CHECK: &str = r#"
param([string]$Address, [int]$Port, [string]$AppPath, [string]$Category)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$interface = Get-NetIPAddress -AddressFamily IPv4 -IPAddress $Address | Select-Object -First 1
if ($Category -eq 'DomainAuthenticated') { $Category = 'Domain' }
$firewall = Get-NetFirewallProfile -PolicyStore ActiveStore -Name $category
if ($firewall.Enabled -eq 'False') { exit 0 }

function Includes-Port($Values) {
    foreach ($value in $Values) {
        if ($value -eq 'Any' -or $value -eq [string]$Port) { return $true }
        if ($value -match '^(\d+)-(\d+)$' -and $Port -ge [int]$Matches[1] -and $Port -le [int]$Matches[2]) {
            return $true
        }
    }
    return $false
}

$allow = $false
$block = $false
foreach ($rule in Get-NetFirewallRule -PolicyStore ActiveStore -Enabled True -Direction Inbound) {
    if ([string]$rule.Profile -ne 'Any' -and $category -notin ([string]$rule.Profile -split ',\s*')) { continue }
    $ports = $rule | Get-NetFirewallPortFilter
    if ($ports.Protocol -notin @('TCP', '6', 'Any') -or !(Includes-Port $ports.LocalPort)) { continue }
    $app = $rule | Get-NetFirewallApplicationFilter
    $program = [Environment]::ExpandEnvironmentVariables($app.Program)
    if ($program -notin @('Any', $AppPath)) { continue }
    $service = $rule | Get-NetFirewallServiceFilter
    if ($service.Service -ne 'Any') { continue }
    # Rules limited to another Windows account (such as a sandbox user) do not apply to this app.
    $security = $rule | Get-NetFirewallSecurityFilter
    if ([string]$security.LocalUser -ne 'Any') { continue }
    if ($rule.Action -eq 'Block') {
        $block = $true
        continue
    }
    # Windows does not report the package of packaged apps, so a program-less allow rule
    # may belong to another app. Only a rule for this executable confirms access.
    if ($program -ne $AppPath) { continue }
    $scope = $rule | Get-NetFirewallAddressFilter
    $alias = $rule | Get-NetFirewallInterfaceFilter
    $type = $rule | Get-NetFirewallInterfaceTypeFilter
    if (('Any' -in $scope.LocalAddress -or $Address -in $scope.LocalAddress) -and
        ('Any' -in $scope.RemoteAddress -or 'LocalSubnet' -in $scope.RemoteAddress) -and
        ('Any' -in $alias.InterfaceAlias -or $interface.InterfaceAlias -in $alias.InterfaceAlias) -and
        $type.InterfaceType -eq 'Any' -and 'Any' -in $ports.RemotePort) {
        $allow = $true
    }
}
if ($block -or $firewall.AllowInboundRules -eq 'False' -or (!$allow -and $firewall.DefaultInboundAction -ne 'Allow')) {
    Write-Output "Could not confirm Windows Firewall allows booth devices to connect to TCP port $Port on the $category profile. Check inbound rules for Fotoshare."
}
"#;

fn is_wireless(name: &str) -> bool {
    ["wi-fi", "wifi", "wireless", "wlan", "802.11"].iter().any(|word| name.contains(word))
}

/// The booth IPv4 address this PC should advertise, or `None` when no suitable network is connected.
pub fn local_ip(host: &str) -> Option<Ipv4Addr> {
    if host != "0.0.0.0" {
        let address = (host, 0)
            .to_socket_addrs()
            .ok()?
            .find_map(|addr| match addr.ip() {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            })?;
        return (!address.is_loopback()).then_some(address);
    }

    let preferred = std::env::var("FOTOSHARE_INTERFACE").unwrap_or_default().to_lowercase();
    let mut candidates: Vec<(bool, Ipv4Addr)> = Vec::new();
    for interface in if_addrs::get_if_addrs().ok()? {
        let name = interface.name.to_lowercase();
        if !preferred.is_empty() && name != preferred {
            continue;
        }
        let IfAddr::V4(v4) = interface.addr else { continue };
        let address = v4.ip;
        if address.is_private() && !(address.is_loopback() || address.is_link_local() || address.is_unspecified()) {
            candidates.push((is_wireless(&name), address));
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let best = |items: &[(bool, Ipv4Addr)]| items.iter().max_by_key(|(wireless, address)| (*wireless, address.to_string())).map(|(_, a)| *a);
    if !preferred.is_empty() || candidates.iter().any(|(wireless, _)| *wireless) {
        return best(&candidates);
    }
    // No Wi-Fi adapter: prefer the interface the OS routes through.
    if let Ok(probe) = UdpSocket::bind("0.0.0.0:0") {
        if probe.connect("192.0.2.1:80").is_ok() {
            if let Ok(IpAddr::V4(routed)) = probe.local_addr().map(|addr| addr.ip()) {
                if candidates.iter().any(|(_, address)| *address == routed) {
                    return Some(routed);
                }
            }
        }
    }
    best(&candidates)
}

#[derive(Default, PartialEq)]
pub struct NetworkWarnings {
    pub profile: Option<String>,
    pub other: Vec<String>,
}

type Profile = (String, String);

#[derive(Default)]
struct RuleSchedule {
    last: Option<(Ipv4Addr, Profile, Instant)>,
}

impl RuleSchedule {
    fn check<T>(
        &mut self,
        address: Ipv4Addr,
        profile: Profile,
        now: Instant,
        run: impl FnOnce(&str) -> T,
    ) -> Option<T> {
        if self.last.as_ref().is_some_and(|(ip, old, checked)| {
            *ip == address && old == &profile && now.duration_since(*checked) < Duration::from_secs(600)
        }) {
            return None;
        }
        let result = run(&profile.0);
        self.last = Some((address, profile, now));
        Some(result)
    }
}

pub fn monitor(host: &str, port: u16, mut update: impl FnMut(NetworkWarnings)) {
    let mut rules = RuleSchedule::default();
    let mut rule_warnings = Vec::new();
    let (send_result, results) = mpsc::channel();
    let mut checking = false;
    loop {
        let tick = Instant::now();
        let profile_warning: Option<String> = None;
        let mut other = Vec::new();
        let mut profile_check = None;
        match local_ip(host) {
            Some(address) if cfg!(windows) => match windows_profile(address) {
                // The firewall rule covers every network profile, so a Public booth network needs no warning.
                Ok(profile) => profile_check = Some((address, profile)),
                Err(error) => other.push(error),
            },
            Some(_) => {}
            None => {
                rules.last = None;
                rule_warnings.clear();
                other.push("No booth IPv4 address found. Connect this PC to the booth Wi-Fi.".to_string());
            }
        }
        let publish = |update: &mut dyn FnMut(NetworkWarnings), warnings: &[String]| {
            update(NetworkWarnings {
                profile: profile_warning.clone(),
                other: other.iter().chain(warnings).cloned().collect(),
            });
        };
        publish(&mut update, &rule_warnings);
        if !checking {
            if let Some((address, profile)) = &profile_check {
                let address = *address;
                checking = rules.check(address, profile.clone(), tick, |category| {
                    let result = send_result.clone();
                    let checked_profile = profile.clone();
                    let category = category.to_owned();
                    std::thread::spawn(move || {
                        let warnings = windows_rules(address, port, &category);
                        let _ = result.send(((address, checked_profile), warnings));
                    });
                }).is_some();
            }
        }
        let interval = Duration::from_secs(30);
        if checking {
            if let Ok((checked, warnings)) = results.recv_timeout(interval.saturating_sub(tick.elapsed())) {
                checking = false;
                if profile_check.as_ref() == Some(&checked) {
                    rule_warnings = warnings;
                    publish(&mut update, &rule_warnings);
                } else {
                    // A result for a different profile must not displace the last displayed result.
                    rules.last = None;
                }
            }
        }
        std::thread::sleep(interval.saturating_sub(tick.elapsed()));
    }
}

fn windows_profile(address: Ipv4Addr) -> Result<Profile, String> {
    let lines = powershell(PROFILE_CHECK, &[&address.to_string()])?;
    lines.iter()
        .find_map(|line| line.strip_prefix("PROFILE: ")?.split_once(' '))
        .map(|(category, name)| (category.to_string(), name.to_string()))
        .ok_or_else(|| "Could not identify the Windows network profile for the booth address.".to_string())
}

fn windows_rules(address: Ipv4Addr, port: u16, category: &str) -> Vec<String> {
    let app_path = std::env::current_exe().map(|path| path.to_string_lossy().to_string()).unwrap_or_default();
    powershell(RULE_CHECK, &[&address.to_string(), &port.to_string(), &app_path, category])
        .unwrap_or_else(|error| vec![error])
}

fn powershell(script: &str, args: &[&str]) -> Result<Vec<String>, String> {
    let args = args.iter().map(|value| format!("'{}'", value.replace('\'', "''")))
        .collect::<Vec<_>>().join(" ");
    let command = format!("& {{ {script} }} {args}");
    let encoded = base64_utf16le(&command);
    let mut process = std::process::Command::new("powershell.exe");
    process.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let error = |detail: &str| format!("Could not verify Windows network and firewall settings. {detail}");
    let output = process.output().map_err(|failure| error(&failure.to_string()))?;
    if !output.status.success() {
        return Err(error(String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::trim)
        .filter(|line| !line.is_empty()).map(str::to_string).collect())
}

#[cfg(test)]
#[test]
fn scans_rules_when_the_address_or_profile_changes_or_the_check_expires() {
    let mut schedule = RuleSchedule::default();
    let now = Instant::now();
    let mut calls = Vec::new();
    let mut poll = |seconds, address, category: &str, name: &str| {
        schedule.check(address, (category.into(), name.into()), now + Duration::from_secs(seconds), |category| {
            calls.push(category.to_string());
        })
    };
    let address = Ipv4Addr::new(192, 168, 1, 10);
    let new_address = Ipv4Addr::new(192, 168, 1, 11);
    assert!(poll(0, address, "Private", "Booth").is_some());
    assert!(poll(30, address, "Private", "Booth").is_none());
    assert!(poll(60, address, "Public", "Booth").is_some());
    assert!(poll(90, address, "Public", "Guest").is_some());
    assert!(poll(120, new_address, "Public", "Guest").is_some());
    assert!(poll(719, new_address, "Public", "Guest").is_none());
    assert!(poll(720, new_address, "Public", "Guest").is_some());
    assert_eq!(calls, ["Private", "Public", "Public", "Public", "Public"]);
}

fn base64_utf16le(text: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = text.encode_utf16().flat_map(|unit| unit.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Advertises `_fotoshare._tcp` on the current booth address and re-advertises when that address changes.
pub struct Advertiser {
    daemon: Option<ServiceDaemon>,
    active: Option<Ipv4Addr>,
}

impl Advertiser {
    pub fn new() -> Self {
        Advertiser { daemon: None, active: None }
    }

    pub fn update(&mut self, address: Option<Ipv4Addr>, port: u16, server_id: &str) -> Result<(), String> {
        if address == self.active {
            return Ok(());
        }
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown();
        }
        self.active = None;
        let Some(address) = address else { return Ok(()) };

        let instance = format!("Fotoshare-{}", &server_id[..server_id.len().min(8)]);
        let host_name = format!("{}.local.", instance.to_lowercase());
        let result = (|| -> Result<ServiceDaemon, String> {
            let daemon = ServiceDaemon::new().map_err(|error| error.to_string())?;
            daemon.disable_interface(IfKind::All).map_err(|error| error.to_string())?;
            daemon
                .enable_interface(IfKind::Addr(IpAddr::V4(address)))
                .map_err(|error| error.to_string())?;
            let properties = [("id", server_id)];
            let info = ServiceInfo::new(SERVICE, &instance, &host_name, address.to_string().as_str(), port, &properties[..])
                .map_err(|error| error.to_string())?;
            daemon.register(info).map_err(|error| error.to_string())?;
            Ok(daemon)
        })();
        match result {
            Ok(daemon) => {
                self.daemon = Some(daemon);
                self.active = Some(address);
                Ok(())
            }
            Err(error) => Err(format!("Could not advertise Fotoshare on {address}: {error}")),
        }
    }
}
