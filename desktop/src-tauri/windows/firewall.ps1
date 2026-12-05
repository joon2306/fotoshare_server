param(
    [Parameter(Mandatory)]
    [ValidateSet('Install', 'Uninstall')]
    [string]$Operation,
    [Parameter(Mandatory)]
    [string]$Program
)

$ErrorActionPreference = 'Stop'
$Program = [IO.Path]::GetFullPath($Program)

# Run only this operation elevated. The installer itself stays per-user.
$applyRule = {
    param([string]$Operation, [string]$Program)
    $ErrorActionPreference = 'Stop'

    # A path-specific identity lets separate per-user installs own separate rules.
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $id = [BitConverter]::ToString(
            $sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($Program.ToUpperInvariant()))
        ).Replace('-', '')
    } finally {
        $sha.Dispose()
    }
    $name = "FotoshareServer-$id"
    $rule = Get-NetFirewallRule -PolicyStore PersistentStore | Where-Object Name -eq $name
    if ($Operation -eq 'Uninstall') {
        if ($rule) {
            Remove-NetFirewallRule -PolicyStore PersistentStore -Name $name
        }
        return
    }

    $settings = @{
        PolicyStore = 'PersistentStore'
        Name = $name
        Description = 'Allow booth phones on the local subnet to reach this Fotoshare Server installation.'
        Direction = 'Inbound'
        Action = 'Allow'
        Enabled = 'True'
        Profile = 'Private'
        Program = $Program
        Protocol = 'TCP'
        RemoteAddress = 'LocalSubnet'
        EdgeTraversalPolicy = 'Block'
    }
    if ($rule) {
        Set-NetFirewallRule @settings -NewDisplayName 'Fotoshare Server (booth LAN)'
    } else {
        New-NetFirewallRule @settings -DisplayName 'Fotoshare Server (booth LAN)' | Out-Null
    }
}

try {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        & $applyRule $Operation $Program
        exit 0
    }

    # Pass the complete command in memory instead of asking the elevated process
    # to reopen a script from the per-user installer temporary directory.
    $escapedProgram = $Program.Replace("'", "''")
    $command = "& { $applyRule } '$Operation' '$escapedProgram'"
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
    $process = Start-Process -FilePath "$PSHOME\powershell.exe" -Verb RunAs -Wait -PassThru `
        -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded
    exit $process.ExitCode
} catch {
    Write-Error -ErrorAction Continue $_
    exit 1
}
