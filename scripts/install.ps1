# roomler install.ps1 -- terminal-driven install of the Roomler node stack on
# Windows, replicating the roomler-setup wizard's steps without a GUI:
# resolve via the roomler.ai proxy -> download -> sha256-verify -> install ->
# enroll -> autostart. Installs roomlerd + the roomler CLI (both inside the
# MSI since P4b) and places the roomler-desktop companion beside them.
#
# NB this file is deliberately ASCII-only: it is served raw over HTTP
# (GET /api/setup/install.ps1) and must parse identically under Windows
# PowerShell 5.1 (which reads BOM-less files as ANSI -- multibyte UTF-8
# punctuation decodes into smart quotes that BREAK the parser) and pwsh 7.
#
# Usage (download-then-run keeps parameters simple):
#
#   irm https://roomler.ai/api/setup/install.ps1 -OutFile install.ps1
#   powershell -ExecutionPolicy Bypass -File .\install.ps1 `
#       -Role daemon-system -Token <enrollment-jwt> [-Server https://roomler.ai] `
#       [-Name $env:COMPUTERNAME]
#
#   (One-liner equivalent:
#     & ([scriptblock]::Create((irm https://roomler.ai/api/setup/install.ps1))) -Role daemon-system -Token <jwt>
#   )
#
#   Or pair in the browser instead of pasting a token (FR-129 A4):
#     powershell -ExecutionPolicy Bypass -File .\install.ps1 -Role daemon-system -Pair [-PairOrg <org-slug>]
#
# Roles (same vocabulary as the roomler-setup wizard):
#   daemon-user     perUser MSI -- Scheduled-Task autostart, no UAC.
#                   Run from a NORMAL (non-elevated) shell -- see -AllowElevated.
#   daemon-machine  perMachine MSI -- SCM service 'Roomler'. ELEVATED shell required.
#   daemon-system   perMachine MSI + SystemContext (pre-logon / lock screen /
#                   UAC control). ELEVATED shell required. Default.
#
#   The default role needs an ELEVATED shell; pass '-Role daemon-user' from a
#   normal shell for a no-admin per-user install.
#   tunnel-client   the roomler CLI only ("reach others") -- zip + user PATH.
#                   Run from a NORMAL (non-elevated) shell -- see -AllowElevated.
#
# Switches:
#   -DownloadOnly   resolve + download + verify, print what WOULD run,
#                   touch nothing else (safe on any box).
#   -NoEnroll       install without enrolling (no token needed).
#   -Pair           pair in the browser instead of pasting a token (FR-129 A4):
#                   roomlerd prints a code and the page to type it on, waits
#                   for the approval, shows the org and the approver (name AND
#                   unique slug, name AND unique username) and asks
#                   "Join ...? [y/N]" on this console before it enrolls. The
#                   token the approval delivers stays inside roomlerd's own
#                   process: never on a command line. Daemon roles only today.
#   -PairOrg SLUG   with -Pair: the org the approval must name. It stands in
#                   for the question (the check, stated in advance), and with
#                   no console to ask on (a remote shell, a scheduler) it is
#                   the only way to enroll.
#   -SkipDesktop    daemon roles: don't fetch roomler-desktop.exe.
#   -Uninstall      remove Roomler from this box: every Roomler MSI product
#                   (either flavour, under its current name or the one it had
#                   before FR-133) registered for this user (HKCU) or
#                   machine-wide (HKLM; needs elevation), plus the
#                   tunnel-client archive install and script-copied leftovers.
#                   Ignores -Role.
#   -AllowElevated  skip the elevated-shell refusal for the per-user roles.
#                   A per-user install from an elevated shell registers in
#                   the ELEVATING account's profile (HKCU + %LOCALAPPDATA%):
#                   under over-the-shoulder elevation that is the ADMIN's
#                   profile, so the interactive user's Settings > Apps never
#                   shows it and the autostart lands in the wrong account.
#                   Only use this on UAC-disabled boxes where the shell is
#                   unavoidably full-token.
#
# The enrollment token is single-use and is never echoed.

[CmdletBinding()]
param(
    [ValidateSet('daemon-user', 'daemon-machine', 'daemon-system', 'tunnel-client')]
    [string]$Role = 'daemon-system',
    # ⚠️ FR-50 — REWRITTEN at serve time by the server that hands you this
    # script (crates/api/src/routes/setup_release.rs), so a script fetched from
    # a self-hosted Roomler enrols against THAT server. Full reasoning in the
    # matching comment in install.sh. ⚠️ The API holds this exact text as a
    # needle and a unit test asserts it appears exactly once, so editing it
    # fails the build rather than silently disabling the substitution.
    [string]$Server = 'https://roomler.ai',
    [string]$Token = '',
    # FR-129 A4 -- pair in the browser instead of pasting a token (header).
    [switch]$Pair,
    [string]$PairOrg = '',
    [string]$Name = $env:COMPUTERNAME,
    [switch]$DownloadOnly,
    [switch]$NoEnroll,
    [switch]$SkipDesktop,
    [switch]$Uninstall,
    [switch]$AllowElevated
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Say([string]$msg)  { Write-Host "==> $msg" }
function Warn([string]$msg) { Write-Host "WARNING: $msg" -ForegroundColor Yellow }

# FR-133 P1 -- the name Apps & Features lists each MSI under (its ARP
# DisplayName). Both lookups below match these EXACT names: a 'Roomler*'
# wildcard would also catch another product. An upgrade replaces the entry --
# Windows Installer matches it by the MSI's UpgradeCode, never by this name --
# but a machine installed before FR-133 P1 keeps its old entry until then, so
# each flavour lists its old name too.
# RETIRED-NAME-ANCHOR(2): the second name in each list is the one every MSI
# before FR-133 P1 registered, one per flavour across the whole wxs history.
# It goes once no machine can still carry an install from before P1.
$MsiNamesPerUser    = @('Roomler', 'Roomler Agent')
$MsiNamesPerMachine = @('Roomler (per-Machine)', 'Roomler Agent (per-Machine)')

function Test-Elevated {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    ([Security.Principal.WindowsPrincipal]$id).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Raw .NET SHA256 rather than Get-FileHash: the cmdlet depends on
# module autoloading (Microsoft.PowerShell.Utility), which constrained
# or oddly-configured hosts sometimes lack; the .NET path works on any
# PowerShell 5.1+ unconditionally.
function Get-Sha256Hex([string]$File) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $fs = [System.IO.File]::OpenRead($File)
        try { $hash = $sha.ComputeHash($fs) } finally { $fs.Dispose() }
    } finally { $sha.Dispose() }
    ($hash | ForEach-Object { $_.ToString('x2') }) -join ''
}

# Verify a file against a "sha256:<hex>" digest (GitHub asset format).
# Soft-skips when the digest is absent (older releases lack it).
function Assert-Sha256([string]$File, [string]$Digest) {
    if (-not $Digest) {
        Warn ("no sha256 digest published for " + (Split-Path -Leaf $File) + " -- skipping verification")
        return
    }
    $want = ($Digest -replace '^sha256:', '').ToLower()
    $got = Get-Sha256Hex -File $File
    if ($got -ne $want) {
        throw "sha256 mismatch for ${File}: got $got, want $want"
    }
    Say ("sha256 verified: " + (Split-Path -Leaf $File))
}

# The release roomlerd.exe links the MSVC runtime dynamically (its C++
# encoder objects), and pre-rc.266 MSIs ship no app-local CRT: on a fresh
# Windows box without any VC++ 2015-2022 x64 redistributable the first
# daemon run dies with a loader dialog ("vcruntime140_1.dll was not
# found" -- field report 2026-07-28). rc.266+ MSIs carry the CRT beside
# the EXEs, but the installer proxy caches releases for ~1h and older
# MSIs stay in the wild -- so best-effort heal the machine here: quietly
# install the official redist when it is missing and we are elevated,
# otherwise warn with the one-liner fix and continue.
function Ensure-VcRuntime {
    $sys32 = Join-Path $env:SystemRoot 'System32'
    $missing = @()
    foreach ($n in @('vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'msvcp140_1.dll')) {
        if (-not (Test-Path (Join-Path $sys32 $n))) { $missing += $n }
    }
    if ($missing.Count -eq 0) { return }
    Say ("VC++ 2015-2022 x64 runtime is missing or incomplete (no " + ($missing -join ', ') + ")")
    if (-not (Test-Elevated)) {
        Warn "cannot install the VC++ runtime without elevation. If the daemon fails to start with a"
        Warn "missing-DLL error, install JUST the runtime from an ELEVATED PowerShell:"
        Warn "  winget install --id Microsoft.VCRedist.2015+.x64 -e"
        Warn "then re-run this installer back in THIS (non-elevated) shell -- do NOT re-run the"
        Warn "installer itself elevated: a per-user install would land in the elevating account's"
        Warn "profile instead of yours."
        return
    }
    $redist = Join-Path $stage 'vc_redist.x64.exe'
    Say "downloading the Microsoft VC++ runtime (aka.ms/vs/17/release/vc_redist.x64.exe)"
    Invoke-WebRequest -UseBasicParsing 'https://aka.ms/vs/17/release/vc_redist.x64.exe' -OutFile $redist
    Say "installing the VC++ runtime (quiet)"
    $p = Start-Process -FilePath $redist -ArgumentList '/install', '/quiet', '/norestart' -Wait -PassThru
    if ($p.ExitCode -eq 1638) {
        Warn "vc_redist reports a newer runtime is already registered (exit 1638) -- continuing"
    } elseif ($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010) {
        throw "vc_redist.x64.exe exited $($p.ExitCode)"
    } else {
        Say "VC++ runtime installed"
    }
}

$stage = Join-Path $env:TEMP ("roomler-install-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Path $stage -Force | Out-Null

$machineRole = $Role -in @('daemon-machine', 'daemon-system')
if ($machineRole -and -not $DownloadOnly -and -not $Uninstall -and -not (Test-Elevated)) {
    Warn "role '$Role' installs the perMachine MSI and needs an ELEVATED shell."
    Warn "Open 'Terminal (Admin)' / an Administrator PowerShell and re-run the same command there,"
    Warn "or stay in this shell and add: -Role daemon-user   (per-user install, no admin needed)."
    throw "role '$Role' requires an elevated PowerShell (or re-run with -Role daemon-user)."
}

# Mirror-image guard: the per-user roles must NOT run elevated. A perUser
# MSI registers its Add/Remove record ONLY in the installing account's HKCU
# (WiX InstallScope='perUser' emits no ALLUSERS), and %LOCALAPPDATA% follows
# the same token -- under over-the-shoulder elevation (admin credentials for
# a standard user's UAC prompt, the norm on corp boxes) BOTH land in the
# ADMIN's profile: the interactive user's Settings > Apps never shows the
# install and the Scheduled Task autostart belongs to the wrong account.
# Field report 2026-07-31 (winhost-a): invisible daemon-user install ->
# blind re-install -> two flavours on one box. -AllowElevated overrides for
# UAC-disabled boxes where every shell is unavoidably full-token.
if (-not $machineRole -and -not $DownloadOnly -and -not $Uninstall -and -not $AllowElevated -and (Test-Elevated)) {
    Warn "role '$Role' is a PER-USER install, but this shell is ELEVATED."
    Warn "If this elevation used a different admin account, the install would register under"
    Warn "THAT account's profile and never appear in your Settings > Apps / Programs & Features."
    Warn "Re-run from a normal (non-elevated) PowerShell. If the VC++ runtime is missing,"
    Warn "install just that part from an elevated shell first:"
    Warn "  winget install --id Microsoft.VCRedist.2015+.x64 -e"
    throw "refusing an elevated '$Role' install (use -AllowElevated only on a UAC-disabled box)."
}

# FR-129 A4 -- one enrollment, two ways to its token: -Token, or a pairing
# roomlerd runs on this console (enroll --pair). The daemon's own process does
# the whole pairing -- the code, the poll, the "Join ...?" question on the
# console, the enroll -- so no token reaches a command line here either.
if ($Pair -and -not $Uninstall) {
    if ($Token) { throw "-Pair and -Token are two ways to the same enrollment: pass one of them." }
    if ($NoEnroll) { throw "-Pair enrolls; it cannot be combined with -NoEnroll." }
    if ($Role -eq 'tunnel-client') {
        throw "-Pair is for the daemon roles today: the roomler CLI has no --pair yet, so a tunnel client pairs in the roomler-setup wizard or enrolls with -Token <tunnel-enrollment-jwt>."
    }
    if ($PairOrg -and ($PairOrg -cnotmatch '^[a-z0-9-]+$')) {
        throw "-PairOrg takes the org's slug (lowercase letters, digits and dashes), got '$PairOrg'."
    }
} elseif ($PairOrg -and -not $Uninstall) {
    throw "-PairOrg applies to -Pair only."
}

# Pre-rendered hint fragment for enroll commands. S1b: ONLY the
# SystemContext flavour reads the machine-global config -- a plain-SCM
# daemon's worker runs user-context and reads the per-user file, so
# writing machine-global for 'daemon-machine' left the daemon
# UNENROLLED while the desktop app said "Enrolled" (field bug).
$mgFlag = ''
if ($Role -eq 'daemon-system') { $mgFlag = ' --machine-global' }

Say "roomler install.ps1 -- role=$Role server=$Server"

# --- daemon roles: MSI (carries roomlerd + the roomler CLI) -----------------

function Install-Daemon {
    if (-not $DownloadOnly) { Ensure-VcRuntime }
    $flavour = 'permachine'
    if ($Role -eq 'daemon-user') { $flavour = 'peruser' }
    Say "resolving the latest $flavour MSI from $Server"
    $health = Invoke-RestMethod -UseBasicParsing "$Server/api/agent/installer/$flavour/health?version=latest"
    $msi = Join-Path $stage $health.filename
    # The file name carries the version; the release tag is a wire name, not
    # something to show (FR-133).
    Say ("downloading " + $health.filename)
    Invoke-WebRequest -UseBasicParsing ($Server + $health.uri) -OutFile $msi
    Assert-Sha256 -File $msi -Digest $health.digest

    $sysCtx = '0'
    if ($Role -eq 'daemon-system') { $sysCtx = '1' }
    $msiArgs = "/i `"$msi`" /qn /norestart"
    if ($machineRole) { $msiArgs = $msiArgs + " ENABLE_SYSTEM_CONTEXT=$sysCtx" }

    $installDir = Join-Path $env:ProgramFiles 'Roomler'
    if ($Role -eq 'daemon-user') { $installDir = Join-Path $env:LOCALAPPDATA 'Programs\Roomler' }
    $daemon = Join-Path $installDir 'roomlerd.exe'

    if ($DownloadOnly) {
        Say "download-only: would run: msiexec $msiArgs"
        $cred = '--token <token>'
        if ($Pair) { $cred = '--pair'; if ($PairOrg) { $cred = "--pair --pair-org $PairOrg" } }
        Say "download-only: would enroll via: '$daemon' enroll --server $Server $cred --name '$Name'$mgFlag"
        if (-not $SkipDesktop) { Say "download-only: would place roomler-desktop.exe into $installDir" }
        return
    }

    Say "installing the MSI (quiet)"
    $proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList $msiArgs -Wait -PassThru
    if ($proc.ExitCode -ne 0) { throw "msiexec exited $($proc.ExitCode)" }
    if (-not (Test-Path $daemon)) { throw "install finished but $daemon is missing" }
    Say "installed: $installDir (roomlerd.exe + roomler.exe on PATH for new shells)"

    # Surface WHERE this install registered + the uninstall escape hatch. A
    # perUser MSI's Add/Remove record lives ONLY in the installing account's
    # HKCU, so print the product code here -- removal must never depend on
    # the user finding an entry in Settings > Apps.
    $uninstRoot = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall'
    $msiNames = $MsiNamesPerMachine
    if ($Role -eq 'daemon-user') {
        $uninstRoot = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
        $msiNames = $MsiNamesPerUser
    }
    $arp = Get-ChildItem $uninstRoot -ErrorAction SilentlyContinue |
        ForEach-Object { Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue } |
        Where-Object { $msiNames -contains $_.DisplayName } |
        Select-Object -First 1
    if ($arp) {
        $hive = ($uninstRoot -split ':')[0]
        Say ("registered: '" + $arp.DisplayName + "' " + $arp.DisplayVersion + " in " + $hive + " (account: " + $env:USERNAME + ")")
        Say ("uninstall later with: msiexec /x " + $arp.PSChildName + "  (or re-run this script with -Uninstall)")
    } else {
        Warn "no Roomler entry found in $uninstRoot after install -- uninstall via: install.ps1 -Uninstall"
    }

    if (-not $SkipDesktop) { Install-Desktop -InstallDir $installDir }

    if ($NoEnroll -or (-not $Token -and -not $Pair)) {
        if (-not $NoEnroll) { Warn "no -Token or -Pair given -- skipping enrollment" }
        Say "enroll later with: & '$daemon' enroll --server $Server --token <enrollment-jwt> --name '$Name'$mgFlag   (or --pair in place of --token)"
        return
    }

    if ($Pair) {
        # FR-129 A4 -- roomlerd pairs in its own process: it prints the code,
        # polls, asks "Join ...?" on the console (CONIN$, never stdin) and
        # enrolls with the token the approval delivered, which therefore never
        # appears on a command line. A refusal -- a no, a -PairOrg the approval
        # did not name, no console and no -PairOrg -- is an exit of 1 with
        # nothing enrolled, and the install stops here, as a failed -Token
        # enroll stops it.
        Say "pairing this machine as '$Name' with $Server -- open the page below and type the code"
        $enrollArgs = @('enroll', '--pair', '--server', $Server, '--name', $Name)
        if ($PairOrg) { $enrollArgs += @('--pair-org', $PairOrg) }
    } else {
        Say "enrolling this machine as '$Name' against $Server (token is single-use, never echoed)"
        $enrollArgs = @('enroll', '--server', $Server, '--token', $Token, '--name', $Name)
    }
    # S1b: machine-global is the SystemContext flavour's config source only
    # (see the $mgFlag comment above).
    if ($Role -eq 'daemon-system') { $enrollArgs += '--machine-global' }
    # FR-102 -- the install trace: tell the server HOW this install happened
    # (the device row's install.method / install.scope). Through the
    # ENVIRONMENT, never the --install-method flag: this script installs
    # whatever release is current, and a daemon from before that flag existed
    # refuses an argument it does not know. An older daemon ignores the vars.
    # Scope follows the role: daemon-system = system (LocalSystem service),
    # daemon-user = per-user (Scheduled Task), daemon-machine = attended (a
    # service without SystemContext, usable only beside a signed-in session).
    $env:ROOMLER_INSTALL_METHOD = 'script-ps1'
    $env:ROOMLER_INSTALL_SCOPE = 'system'
    if ($Role -eq 'daemon-user') { $env:ROOMLER_INSTALL_SCOPE = 'per-user' }
    if ($Role -eq 'daemon-machine') { $env:ROOMLER_INSTALL_SCOPE = 'attended' }
    try {
        & $daemon @enrollArgs
        $enrollExit = $LASTEXITCODE
    } finally {
        # $env: is process-wide, and an `irm | iex` run shares the caller's
        # process: left set, a later hand-typed enroll in the same window
        # would be recorded as this script's.
        Remove-Item Env:ROOMLER_INSTALL_METHOD, Env:ROOMLER_INSTALL_SCOPE -ErrorAction SilentlyContinue
    }
    if ($enrollExit -ne 0) {
        if ($Pair) {
            $orgHint = ''
            if ($PairOrg) { $orgHint = " --pair-org $PairOrg" }
            throw "not enrolled (roomlerd exited $enrollExit; see above). Run this again with -Pair, or enroll later with: & '$daemon' enroll --pair$orgHint --server $Server --name '$Name'$mgFlag"
        }
        throw "enrollment failed (exit $enrollExit)"
    }

    # Kick the autostart so the daemon picks up the fresh config now
    # rather than at the next logon / service cycle. Best-effort.
    if ($Role -eq 'daemon-user') {
        # #3801: the task is this account's own (Roomler-<SID>; Roomler on a
        # release before it), and the daemon knows which, so it starts it.
        Say "starting this account's Scheduled Task"
        & $daemon service start | Out-Null
        if ($LASTEXITCODE -ne 0) { Warn "roomlerd service start exited $LASTEXITCODE; the daemon starts at the next sign-in" }
    } else {
        Say "restarting the 'Roomler' service so it picks up the enrollment"
        try { Restart-Service -Name Roomler -Force } catch { Warn "Restart-Service Roomler: $_" }
    }
    # FR-84 D6: the daemon opens the companion ONCE after a fresh install (the
    # Welcome tour) in the signed-in desktop session, and registers it to start
    # at login ('Roomler Desktop' under ...\CurrentVersion\Run). Nothing to do
    # here -- say so, so an unattended run's log explains the window.
    if (-not $SkipDesktop) {
        Say "on a fresh install the Roomler app opens on the signed-in desktop in a few seconds (Welcome tour)"
    }
}

# The desktop companion is a standalone release EXE (not in the MSI).
# Placing it BESIDE roomlerd.exe is the supported layout -- the tray
# resolves the daemon as a sibling of its own EXE.
function Install-Desktop([string]$InstallDir) {
    Say "resolving roomler-desktop from $Server"
    try {
        $releases = Invoke-RestMethod -UseBasicParsing "$Server/api/agent/latest-release"
        $asset = $null
        foreach ($r in $releases) {
            if ($r.tag_name -notlike 'agent-v*' -or $r.draft) { continue }
            $asset = $r.assets | Where-Object {
                $_.name -like 'roomler-desktop-*-x86_64-pc-windows-msvc*.exe' -and $_.name -notlike '*.sha256'
            } | Select-Object -First 1
            if ($asset) { break }
        }
        if (-not $asset) { Warn "no roomler-desktop asset found in the recent roomlerd releases -- skipped"; return }
        $exe = Join-Path $stage 'roomler-desktop.exe'
        Say ("downloading " + $asset.name)
        Invoke-WebRequest -UseBasicParsing $asset.browser_download_url -OutFile $exe
        Assert-Sha256 -File $exe -Digest $asset.digest
        Copy-Item $exe (Join-Path $InstallDir 'roomler-desktop.exe') -Force
        Say "placed roomler-desktop.exe in $InstallDir"
    } catch {
        Warn "roomler-desktop install skipped: $_"
    }
}

# RETIRED-NAME-ANCHOR-BEGIN
# The roomler-tunnel paths and probes from here on are the install layout on
# hosts that predate the rename; the script has to keep finding what is
# actually there.
# --- tunnel-client role: CLI zip + user PATH --------------------------------

function Install-TunnelClient {
    Say "resolving the CLI zip via $Server/api/tunnel/installer/windows-x86_64/health"
    $health = Invoke-RestMethod -UseBasicParsing "$Server/api/tunnel/installer/windows-x86_64/health?version=latest"
    $zip = Join-Path $stage $health.filename
    Say ("downloading " + $health.filename + " (tag " + $health.tag + ")")
    Invoke-WebRequest -UseBasicParsing ($Server + $health.uri) -OutFile $zip
    Assert-Sha256 -File $zip -Digest $health.digest

    # The roomler-setup wizard's canonical per-user install root -- a
    # script install lands where the wizard (and its detect) expects.
    $installDir = Join-Path $env:LOCALAPPDATA 'roomler\roomler-tunnel\Programs\roomler-tunnel'

    if ($DownloadOnly) {
        Say "download-only: would extract to $installDir, append it to the user PATH,"
        Say "download-only: then enroll via: roomler.exe enroll --server $Server --token <token> --name '$Name'"
        return
    }

    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    Expand-Archive -Path $zip -DestinationPath $installDir -Force
    # Archives ship BOTH names since the P3d rename; prefer 'roomler'.
    $cli = $null
    foreach ($n in @('roomler.exe', 'roomler-tunnel.exe')) {
        $found = Get-ChildItem -Path $installDir -Filter $n -Recurse | Select-Object -First 1
        if ($found) { $cli = $found.FullName; break }
    }
    if (-not $cli) { throw "no roomler.exe / roomler-tunnel.exe in the extracted archive" }
    $cliDir = Split-Path -Parent $cli
    Say "installed: $cli"

    $userPath = [Environment]::GetEnvironmentVariable('PATH', 'User')
    if (-not ($userPath -split ';' | Where-Object { $_ -eq $cliDir })) {
        [Environment]::SetEnvironmentVariable('PATH', ($userPath.TrimEnd(';') + ';' + $cliDir), 'User')
        Say "appended $cliDir to the user PATH (new shells)"
    }
    $env:PATH = "$env:PATH;$cliDir"

    if ($NoEnroll -or -not $Token) {
        if (-not $NoEnroll) { Warn "no -Token given -- skipping enrollment" }
        Say "enroll later with: & '$cli' enroll --server $Server --token <tunnel-enrollment-jwt> --name '$Name'"
        return
    }
    Say "enrolling this tunnel client as '$Name' against $Server (token is single-use, never echoed)"
    & $cli enroll --server $Server --token $Token --name $Name
    if ($LASTEXITCODE -ne 0) { throw "enrollment failed (exit $LASTEXITCODE)" }
}

# --- uninstall: every Roomler install this account can see ------------------

# #3801 -- does the Scheduled Task $Name run as the account $Sid? Every
# account's per-user install held the shared name before #3801, so one under it
# is this account's only when its principal says so: a SID, or an account name
# resolved to one. A definition this account may not read, one that does not
# parse and a name that does not resolve are not its own.
function Test-OwnTask([string]$Name, [string]$Sid) {
    try {
        $out = schtasks /Query /TN $Name /XML 2>$null
        if ($LASTEXITCODE -ne 0 -or -not $out) { return $false }
        $id = ([xml]($out -join "`n")).Task.Principals.Principal.UserId
        if (-not $id) { return $false }
        if ($id -notmatch '^S-1-') {
            $id = (New-Object System.Security.Principal.NTAccount($id)).Translate([System.Security.Principal.SecurityIdentifier]).Value
        }
        return ($id -eq $Sid)
    } catch { return $false }
}

function Uninstall-Roomler {
    # 1) MSI products, both hives. HKCU = perUser flavour (visible only to
    #    the account that installed it -- the reason -Uninstall exists);
    #    HKLM = perMachine flavours (need elevation to remove).
    $roots = @(
        @{ Hive = 'HKCU'; Path = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' },
        @{ Hive = 'HKLM'; Path = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall' }
    )
    #    Either flavour, under its current name or its pre-FR-133 one (the
    #    $MsiNames* lists at the top): a machine installed before FR-133 P1
    #    still lists the old name.
    $msiNames = $MsiNamesPerUser + $MsiNamesPerMachine
    $found = @()
    foreach ($r in $roots) {
        Get-ChildItem $r.Path -ErrorAction SilentlyContinue |
            ForEach-Object { Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue } |
            Where-Object { ($msiNames -contains $_.DisplayName) -and $_.PSChildName -like '{*}' } |
            ForEach-Object {
                $found += @{ Hive = $r.Hive; Code = $_.PSChildName; Name = $_.DisplayName; Version = $_.DisplayVersion }
            }
    }
    if ($found.Count -eq 0) {
        Say "no Roomler MSI registered for this account or machine-wide."
    }
    foreach ($p in $found) {
        if ($p.Hive -eq 'HKLM' -and -not (Test-Elevated)) {
            Warn ("'" + $p.Name + "' " + $p.Version + " is a perMachine install -- re-run -Uninstall from an")
            Warn ("ELEVATED PowerShell to remove it, or run: msiexec /x " + $p.Code + " /qn")
            continue
        }
        # Best-effort pre-stop so msiexec's FilesInUse never wedges a /qn
        # uninstall (the rc.236 self-update lesson): the MSI's own custom
        # actions also stop these, this just makes it deterministic.
        # The try matters on Windows PowerShell 5.1: under
        # $ErrorActionPreference = 'Stop', a native command whose stderr is
        # redirected turns that stderr into a TERMINATING error, so a
        # schtasks that complains (a task not running, or already gone)
        # aborted the whole uninstall before msiexec ran (measured, FR-133).
        # #3801: only this account's tasks. Its own name is Roomler-<SID>; the
        # shared Roomler of a release before #3801 is ended only when it runs
        # as this account, because an elevated run would end another
        # account's daemon too.
        if ($p.Hive -eq 'HKCU') {
            $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
            foreach ($t in @("Roomler-$sid", 'Roomler')) {
                if ($t -eq 'Roomler' -and -not (Test-OwnTask $t $sid)) { continue }
                try { schtasks /End /TN $t 2>$null | Out-Null } catch {}
            }
        }
        else { try { Stop-Service -Name Roomler -Force -ErrorAction SilentlyContinue } catch {} }
        Say ("uninstalling '" + $p.Name + "' " + $p.Version + " (" + $p.Code + ", " + $p.Hive + ")")
        $proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList ("/x " + $p.Code + " /qn /norestart") -Wait -PassThru
        if ($proc.ExitCode -ne 0) { Warn ("msiexec /x exited " + $proc.ExitCode) } else { Say "uninstalled." }
    }

    # 1b) FR-84 D6: the companion's login start. The MSI's uninstall custom
    #     action removes it (service uninstall); this is the belt for a host
    #     whose MSI record was already gone. HKCU always; HKLM needs elevation.
    $runKeys = @('HKCU:\Software\Microsoft\Windows\CurrentVersion\Run')
    if (Test-Elevated) { $runKeys += 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' }
    foreach ($rk in $runKeys) {
        if (Get-ItemProperty -Path $rk -Name 'Roomler Desktop' -ErrorAction SilentlyContinue) {
            try {
                Remove-ItemProperty -Path $rk -Name 'Roomler Desktop' -ErrorAction Stop
                Say "removed the Roomler Desktop login start ($rk)"
            } catch { Warn "could not remove the Roomler Desktop login start in ${rk}: $_" }
        }
    }

    # 2) Script-copied leftovers the MSI never owned: roomler-desktop.exe
    #    (placed by Install-Desktop or the wizard) with the two files the
    #    wizard's swap and the daemon's refresh leave beside it (the names
    #    INSTALL_DIR_PRODUCT_FILES lists in agents/roomlerd/src/install_cleanup.rs),
    #    + the then-empty install dir. #3247 item 12: with the sidecars left the
    #    dir never emptied, and in Program Files only an administrator may delete.
    $companion = @('roomler-desktop.exe', 'roomler-desktop.exe.version', 'roomler-desktop.exe.old')
    $machineDir = Join-Path $env:ProgramFiles 'Roomler'
    foreach ($dir in @($machineDir, (Join-Path $env:LOCALAPPDATA 'Programs\Roomler'))) {
        $found = @($companion | ForEach-Object { Join-Path $dir $_ } | Where-Object { Test-Path $_ })
        if ($found.Count -eq 0) { continue }
        if ($dir -eq $machineDir -and -not (Test-Elevated)) {
            Warn "left $($found -join ', '): only an administrator may remove them. Run this again from a PowerShell started as administrator."
            continue
        }
        Get-Process -Name 'roomler-desktop' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -like ($dir + '*') } | Stop-Process -Force -PassThru -ErrorAction SilentlyContinue |
            Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
        foreach ($f in $found) {
            try {
                Remove-Item $f -Force -ErrorAction Stop
                Say "removed leftover $f"
            } catch { Warn "could not remove ${f}: $_" }
        }
        if (-not (Get-ChildItem $dir -Force -ErrorAction SilentlyContinue)) { Remove-Item $dir -Force -ErrorAction SilentlyContinue }
    }

    # 3) The tunnel-client role (archive install -- by construction it has
    #    NO Add/Remove record anywhere): dir + its user-PATH entry. FR-159:
    #    the dir's `config\` holds the enrollment (the config and the
    #    client's own id), and an uninstall keeps it, so a reinstall is the
    #    same client. Deleting that folder removes the enrollment.
    $tcRoot = Join-Path $env:LOCALAPPDATA 'roomler\roomler-tunnel'
    if (Test-Path $tcRoot) {
        try {
            Get-Process -Name 'roomler', 'roomler-tunnel' -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -like ($tcRoot + '*') } | Stop-Process -Force -ErrorAction SilentlyContinue
            $userPath = [Environment]::GetEnvironmentVariable('PATH', 'User')
            if ($userPath) {
                $kept = ($userPath -split ';' | Where-Object { $_ -and ($_ -notlike ($tcRoot + '*')) }) -join ';'
                if ($kept -ne $userPath) {
                    [Environment]::SetEnvironmentVariable('PATH', $kept, 'User')
                    Say "removed the tunnel-client entry from the user PATH"
                }
            }
            Get-ChildItem -LiteralPath $tcRoot -Force -ErrorAction Stop |
                Where-Object { $_.Name -ne 'config' } |
                Remove-Item -Recurse -Force -ErrorAction Stop
            if (Get-ChildItem -LiteralPath $tcRoot -Force -ErrorAction SilentlyContinue) {
                Say "kept the tunnel client's enrollment in $(Join-Path $tcRoot 'config'): delete that folder to remove it"
            } else {
                Remove-Item -Force -LiteralPath $tcRoot
                Say "removed $tcRoot"
            }
        } catch { Warn "tunnel-client cleanup: $_" }
    }
}

# --- main -------------------------------------------------------------------

try {
    if ($Uninstall) { Uninstall-Roomler }
    elseif ($Role -eq 'tunnel-client') { Install-TunnelClient }
    else { Install-Daemon }
    Say "done."
} finally {
    Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
}
# RETIRED-NAME-ANCHOR-END
