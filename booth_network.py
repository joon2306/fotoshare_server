"""Booth interface selection, Windows startup checks, and DNS-SD."""
import base64
import ipaddress
import os
import re
import socket
import subprocess
import sys

import ifaddr
from zeroconf import IPVersion, ServiceInfo, Zeroconf

SERVICE = "_fotoshare._tcp.local."
WINDOWS_CHECK = r"""
param([string]$Address, [int]$Port, [string]$PythonPath)

$ErrorActionPreference = 'Stop'
$interface = Get-NetIPAddress -AddressFamily IPv4 -IPAddress $Address | Select-Object -First 1
$profile = Get-NetConnectionProfile -InterfaceIndex $interface.InterfaceIndex
if ($profile.NetworkCategory -ne 'Private') {
    Write-Output "Network '$($profile.Name)' is $($profile.NetworkCategory). Set the booth Wi-Fi profile to Private."
}

$category = if ($profile.NetworkCategory -eq 'DomainAuthenticated') { 'Domain' } else { [string]$profile.NetworkCategory }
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
    if ($program -notin @('Any', $PythonPath) -or $app.Package -ne 'Any') { continue }
    $service = $rule | Get-NetFirewallServiceFilter
    if ($service.Service -ne 'Any') { continue }
    if ($rule.Action -eq 'Block') {
        $block = $true
        continue
    }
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
"""


def local_ip(host):
    if host != "0.0.0.0":
        try:
            address = ipaddress.IPv4Address(socket.gethostbyname(host))
        except OSError:
            return None
        return str(address) if not address.is_loopback else None
    preferred = os.environ.get("FOTOSHARE_INTERFACE", "").casefold()
    candidates = []
    for adapter in ifaddr.get_adapters():
        names = (adapter.name.casefold(), adapter.nice_name.casefold())
        if preferred and all(preferred != name for name in names):
            continue
        wireless = any(re.search(r"wi.?fi|wireless|wlan|802\.11", name) for name in names)
        for ip in adapter.ips:
            if ip.is_IPv4:
                address = ipaddress.IPv4Address(ip.ip)
                if address.is_private and not (address.is_loopback or address.is_link_local or address.is_unspecified):
                    candidates.append((wireless, str(address)))
    if not candidates:
        return None
    if preferred or any(wireless for wireless, _ in candidates):
        return max(candidates)[1]
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        try:
            probe.connect(("192.0.2.1", 80))
            routed = probe.getsockname()[0]
            if any(routed == address for _, address in candidates):
                return routed
        except OSError:
            pass
    return max(candidates)[1]


def startup_checks(host, port):
    address = local_ip(host)
    if not address:
        print("No booth IPv4 address found. Connect this PC to the booth Wi-Fi.", flush=True)
        return
    if os.name != "nt":
        return
    args = [address, str(port), sys.executable]
    quoted = " ".join("'" + value.replace("'", "''") + "'" for value in args)
    command = f"& {{ {WINDOWS_CHECK} }} {quoted}"
    encoded = base64.b64encode(command.encode("utf-16-le")).decode("ascii")
    try:
        result = subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
            capture_output=True, text=True, timeout=25, creationflags=subprocess.CREATE_NO_WINDOW,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        print(f"Could not verify Windows network and firewall settings: {exc}", flush=True)
        return
    if result.stdout.strip():
        print(result.stdout.strip(), flush=True)
    if result.returncode:
        print(f"Could not verify Windows network and firewall settings. {result.stderr.strip()}", flush=True)


def advertise(host, port, server_id, stop):
    instance = f"Fotoshare-{server_id[:8]}"
    dns = None
    active = None
    try:
        while not stop.is_set():
            address = local_ip(host)
            if address != active:
                if dns:
                    dns.close()
                    dns = None
                    active = None
                if address:
                    try:
                        dns = Zeroconf(interfaces=[address], ip_version=IPVersion.V4Only)
                        info = ServiceInfo(SERVICE, f"{instance}.{SERVICE}",
                                           addresses=[socket.inet_aton(address)], port=port,
                                           properties={"id": server_id},
                                           server=f"{instance.lower()}.local.")
                        dns.register_service(info)
                        active = address
                    except Exception as exc:
                        print(f"Could not advertise Fotoshare on {address}: {exc}", flush=True)
                        if dns:
                            dns.close()
                            dns = None
            stop.wait(5)
    finally:
        if dns:
            dns.close()

