# RETIRED-NAME-ANCHOR-BEGIN
# The one retired name left in this file is the Apps & Features entry's name
# before FR-133 P1, which a machine installed then still shows until its next
# update (see Uninstall). This file ships to operators, so a wrong instruction
# here is a support ticket. INVARIANT: a retired name here must be one a user
# can actually see on their machine. docs/fr/FR-21, docs/fr/FR-133
Roomler — README
================

roomlerd, the Roomler daemon, runs on this machine, maintains an
outbound WebSocket connection to the Roomler API, and (on demand) serves
a WebRTC peer directly to a browser controller. All screen video and
input events travel on that P2P channel — the Roomler server never sees
them.

Installation
------------
This installer placed the daemon `roomlerd.exe` and the `roomler` CLI
at:

    %LOCALAPPDATA%\Programs\Roomler\roomlerd.exe
    %LOCALAPPDATA%\Programs\Roomler\roomler.exe

The install directory is appended to your user PATH, so `roomler`
and `roomlerd` work from any NEW terminal. No admin rights were
required (per-user install, no UAC).

Configuration is stored under `%APPDATA%\roomler\roomler\` once you run
the enroll step below.

First-time setup
----------------
Open PowerShell (no need to run as administrator) and run:

    $roomlerd = "$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe"

    # 1. Get an enrollment token at https://roomler.ai/
    #    (Devices -> Enroll -> Device).
    #    It is valid for 10 minutes and can only be used once.
    #
    # 2. Enroll this machine:
    & $roomlerd enroll `
        --server https://roomler.ai/ `
        --token <paste-enrollment-jwt> `
        --name $env:COMPUTERNAME

    # 3. Run the daemon (foreground — confirm capture + signalling work):
    $env:RUST_LOG = "roomlerd=debug,webrtc=info"
    & $roomlerd run

You should see log lines like:
    agent starting
    signalling connected
    awaiting session

At that point this machine appears (online) on the Devices page at
https://roomler.ai/. A controller can click "Connect" to open a remote
desktop session.

Autostart on logon (registered automatically since 0.1.54)
----------------------------------------------------------
The MSI registers the auto-start hook automatically on install + on
every upgrade. After running the MSI you should already have a
Scheduled Task of your account's own, `Roomler-<SID>`, with the
resilience XML (battery-defeat, single-instance belt). <SID> is your
account's SID, which `whoami /user` prints, so each account on one
machine has a task of its own. An install from before this release has
`Roomler` until its next update moves it. The task runs roomlerdw.exe,
a launcher with no window that starts roomlerd.exe, so no terminal
opens on your desktop; the daemon's output, its errors included, is in
its rolling log file. Confirm with:

    & $roomlerd service status      # "Auto-start: installed"
    schtasks /Query /TN Roomler-<SID> /FO LIST

If you ever need to manage the hook manually (e.g. after restoring a
backup, or to repair a task an elevated install left, below):

    & $roomlerd service install     # register / re-register
    & $roomlerd service uninstall   # tear down
    & $roomlerd service status      # query state

Earlier versions (0.1.49 and below) used a simpler `schtasks /Create
/SC ONLOGON` registration without the resilience settings — those
upgrade automatically once the new MSI lands.

Before FR-150, a task registered from an elevated prompt (the MSI or
the wizard run as administrator, for instance) was owned by
Administrators, and its own account could only read it. So the
account's updates could not register it again: the MSI's
RegisterAutostart failed (Return="ignore", so the install completed)
and the daemon stayed down until the next sign-in. Each task now names
a security descriptor of its account's own, so a new task stays that
account's to replace, whichever prompt registered it. A task left like
that before keeps its old descriptor until it is registered again from
an elevated prompt, once, as the account whose task it is:

    & $roomlerd service install     # in an elevated prompt

That deletes the task and registers it again, and deletes that
account's legacy `Roomler` task too. Until then `service status` and
the daemon's log name the task, and each update leaves a task named
`Roomler start-<SID>` that starts the daemon one, three and ten minutes
later and deletes itself within the hour. Setting `ROOMLERD_TASK_SD=0`
in the environment of `service install` registers the task as before.

Auto-update
-----------
On every start and every 4 hours, roomlerd checks roomler.ai's release
feed (GitHub as the fallback) for a newer version. If one is available,
it downloads the MSI and spawns `msiexec` to install it, then exits so
the installer can overwrite the binary. The Scheduled Task registered
by `service install` relaunches the new version on the next login.

Disable for air-gapped deployments with:

    setx ROOMLERD_AUTO_UPDATE 0

Manual check without installing:

    & $roomlerd self-update --check-only

Optional: Windows Service mode (since 0.1.58)
---------------------------------------------
For fleet / unattended deployments where the host needs to be reachable
*before* anyone logs in (e.g. driving the lock screen for remote
login), roomlerd ships an opt-in alternative to the per-user
Scheduled Task: it can register itself with the Service Control
Manager as `Roomler`, running under LocalSystem with
AutoStart at boot.

Two ways to get there:

  Option A: download the **per-Machine MSI** (since 0.2.x). The
  release page on GitHub publishes two MSIs side-by-side:
      roomlerd-<version>-x86_64-pc-windows-msvc.msi
      roomlerd-<version>-perMachine-x86_64-pc-windows-msvc.msi
  The per-Machine MSI installs files under %ProgramFiles%
  \Roomler and auto-registers the SCM service via a deferred
  custom action. UAC fires once during install. Single
  msiexec invocation, no elevated-PS follow-up. Recommended for
  managed-fleet deployments via group policy / Intune.

  The two MSI flavours are mutually exclusive: each refuses to
  install if the other is already present. Uninstall one before
  switching. The per-User MSI never auto-registers the SCM service
  because perUser installs run in a filtered token that lacks
  CreateService rights.

  Option B: install the **per-User MSI** (this one), then manually
  promote to service mode. Open an elevated PowerShell ("Terminal
  (Admin)"):

    & "$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe" `
        service install --as-service

The SCM service supervises a per-session worker via WTSQueryUserToken
+ CreateProcessAsUserW: when a user logs in, the service spawns
`roomlerd run` in their session; on logoff / fast-user-switch
the worker is replaced; on Stop the worker is terminated.

Service-mode and Scheduled-Task-mode are independent — installing the
service does not remove the Scheduled Task. To avoid both auto-launching
the same daemon, uninstall the Scheduled Task first:

    & $roomlerd service uninstall                # remove Scheduled Task
    & $roomlerd service install --as-service     # register SCM service

Inspect / manage:

    & $roomlerd service status --as-service      # NotInstalled / Stopped / Running
    Get-Service Roomler           # PowerShell native
    sc.exe stop Roomler           # explicit stop

Pre-logon SYSTEM-context capture (the daemon itself running capture +
input under SYSTEM when no user is logged in) is planned for a future
release; today, service mode idles until the first user login.

Note on privileges
------------------
The daemon intentionally runs un-elevated:

 * Windows UIPI blocks input injection into elevated windows from a
   non-elevated process. That is by design — a connected controller
   cannot take over a UAC prompt on this machine.
 * DXGI screen capture requires an interactive user session (it cannot
   run as a Windows service in session 0).

If you want the controller to interact with an elevated window, restart
that window un-elevated, or use the Windows Security Attention Sequence
(Ctrl+Alt+Delete) on the local keyboard yourself.

Uninstall
---------
Settings -> Apps -> Installed apps -> Roomler -> Uninstall. The
per-Machine MSI is listed as "Roomler (per-Machine)". A machine
installed by an older release still lists
"Roomler Agent" / "Roomler Agent (per-Machine)" until its next update.

NOTE (per-User MSI): the Add/Remove record lives ONLY in the HKCU hive
of the account that ran the install. If the install ran from an
elevated shell using a DIFFERENT admin account (over-the-shoulder UAC),
your Settings > Apps will not show it — look under that admin account,
or use one of the account-independent routes below.

From PowerShell (either finds the product code for you):

    # one-shot, removes every Roomler install this account can see:
    & ([scriptblock]::Create((irm https://roomler.ai/api/setup/install.ps1))) -Uninstall

    # or manually:
    Get-ChildItem HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall,
                  HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall |
        Get-ItemProperty |
        Where-Object DisplayName -in 'Roomler', 'Roomler (per-Machine)',
                                     'Roomler Agent', 'Roomler Agent (per-Machine)' |
        Select-Object DisplayName, DisplayVersion, PSChildName
    msiexec /x {product-code-from-PSChildName}

Logs
----
roomlerd writes to stderr. To capture a log file for troubleshooting:

    & $roomlerd run 2>&1 | Tee-Object -FilePath "$env:TEMP\roomlerd.log"

Set `RUST_LOG=roomlerd=debug,webrtc=debug` for verbose output.

Support
-------
Project:  https://roomler.ai/
Source:   https://github.com/gjovanov/roomler-ai
# RETIRED-NAME-ANCHOR-END
