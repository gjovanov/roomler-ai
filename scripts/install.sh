#!/bin/sh
# roomler install.sh — terminal-driven install of the Roomler node stack
# (Linux + macOS), replicating the roomler-setup wizard's steps without a
# GUI: resolve via the roomler.ai proxy → download → sha256-verify →
# install → enroll → autostart.
#
# Usage (pipe from the API, or run a checked-out copy):
#
#   curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
#       --role daemon --token <enrollment-jwt> [--server https://roomler.ai] \
#       [--name "$(hostname)"]
#
#   Roles:
#     daemon  — the roomlerd daemon ("be accessed"): Linux .deb / macOS .pkg,
#               enrolls with an AGENT enrollment token (Devices → Enroll → Device),
#               enables the packaged autostart (systemd user unit; on a Mac, see --one-row).
#     tunnel  — the roomler CLI only ("reach others"): enrolls with a TUNNEL
#               enrollment token (Devices → Enroll → Tunnel client).
#
#   --system          (daemon role, Linux only) install as a ROOT systemd
#                     SYSTEM service instead of the per-user unit. Pick this
#                     for a headless / server / WSL node: root is what lets
#                     the overlay bring up its TUN. It shows the person's
#                     GNOME or KDE desktop while it is on screen (FR-95/113).
#                     Config goes to /etc/roomler/config.toml. Both kinds
#                     update unattended: a system install's root daemon
#                     installs its own updates, and a per-user install gets a
#                     root update helper (roomler-update.timer + .path, FR-96)
#                     that installs them for it.
#
#   --download-only   resolve + download + verify, print what WOULD run, touch
#                     nothing else (safe on any box).
#   --no-enroll       install without enrolling (no token needed); prints the
#                     enroll command to run later.
#
#   Or pair in the browser instead of pasting a token (FR-129 A4):
#
#   curl -fsSL https://roomler.ai/api/setup/install.sh | sh -s -- \
#       --role daemon --pair [--pair-org <org-slug>] [--server …] [--name …]
#
#   --pair            prints a code and the page to type it on; sign in there
#                     (or create an account and an org), type the code, approve.
#                     The daemon then shows the org and the approver — name AND
#                     unique slug, name AND unique username — and asks
#                     "Join …? [y/N]" on this terminal before it enrolls. The
#                     token the approval delivers stays inside the daemon's
#                     own process: never on a command line, never on disk
#                     outside the enrolled config.
#   --pair-org SLUG   with --pair: the org the approval must name. It stands in
#                     for the question (the check, stated in advance), and with
#                     no terminal to ask on it is the only way to enroll.
#
# The desktop companion (roomler-desktop) rides IN the macOS .pkg. On Linux it
# is a SEPARATE .deb (FR-27), or .rpm on Fedora, the RHEL family and openSUSE
# (FR-93 P6d) — installed automatically when this box has a
# graphical session, since the companion is the device's consent PROMPT
# surface and a device set to "Prompt on host" without one cannot ask anybody.
#   --desktop / --no-desktop   force that decision either way.
#
# FR-129 B0 — the two HALVES of a daemon install, for a GUI that elevates once
# through the desktop's own prompt (pkexec on Linux, osascript "with
# administrator privileges" on macOS) and runs everything else as the person:
#
#   --privileged-steps   only what needs root: the package (and the tarball's
#                        owner repair), the macOS root-half marker, the FR-96
#                        update helper, the Linux companion package, the SYSTEM
#                        unit. Refuses to run unprivileged. A release that
#                        publishes no digest is an ERROR here, where the
#                        terminal path only warns: root installs nothing it
#                        cannot verify.
#   --user-steps         only what runs as the person: the systemd user unit,
#                        the LaunchAgent kickstart. Refuses to run as root.
#   --config-from FILE   (with --privileged-steps) a SYSTEM-scope config the
#                        caller enrolled in its own process: the Linux
#                        --system unit's, or the macOS root half's — which it
#                        also requests, as --daemon-token does on a terminal.
#                        A config already at the target is NOT replaced: the
#                        installed daemon folds the new enrollment into it
#                        (`roomlerd adopt-enrollment`), keeping the operator's
#                        settings — FR-129 B1, #2338 — and a running root
#                        unit is restarted onto the result.
#   --config-take KEYS   (with --config-from) comma-separated config keys to
#                        copy from FILE on top of a kept config: the options
#                        the person set by hand in the wizard.
#
# Neither half takes a token. The caller enrolls in-process between them, as
# the Windows wizard does, because a token on a command line is readable by
# every process on the host. Without either flag this script runs both halves
# in today's order, with today's sudo prompts.
#
# Conventions: POSIX sh (no bashisms), curl -fsSL, /tmp staging, sudo only
# where the target dir demands it. The enrollment token is single-use and is
# never echoed.
main() { exec </dev/null # #3931: the whole script is this one function, and its end says why
set -eu

# ⚠️ FR-50 — this line is REWRITTEN at serve time by the server that hands you
# this script (`crates/api/src/routes/setup_release.rs`), so a script fetched
# from a self-hosted Roomler enrols against THAT server and not the hosted one.
# A piped script cannot see the URL it was fetched from — there is no $0 and no
# filename — so the substitution has to happen on the server side. The literal
# below is the default for a checkout, and it is also what a server serves
# UNCHANGED when its own `app.frontend_url` is not a plain scheme://host[:port].
# `--server` still overrides either.
#
# ⚠️ The API holds this exact text as a needle and a unit test asserts it
# appears exactly once, so editing it fails the build rather than silently
# disabling the substitution. Change both together.
SERVER="https://roomler.ai"
ROLE=""
TOKEN=""
# FR-129 A4 — pair in the browser instead of pasting a token (see the header).
PAIR=0
PAIR_ORG=""
NAME="$(hostname 2>/dev/null || echo roomler-device)"
DOWNLOAD_ONLY=0
SYSTEM=0
# Machine-global config for the --system (root) flow. The system unit starts
# at boot before any login, so a $HOME-derived path would be unreachable —
# and as root $HOME is /root, where the agent's appdirs resolver would look
# in the wrong tree entirely. Must match roomlerd.service's ROOMLERD_CONFIG.
SYSTEM_CONFIG="/etc/roomler/config.toml"
# macOS's privileged half has its OWN path, and it is NOT $SYSTEM_CONFIG above:
# com.roomler.daemon.plist passes it explicitly as `--config`, and the agent's
# root-aware config ladder is Linux-only. Reusing one variable for both would
# enroll into a file nothing reads.
# FR-46 P5a moved this off the retired name; the .pkg postinstall migrates an
# existing Mac and both gates it guards dual-read during the changeover.
MACOS_DAEMON_CONFIG="/etc/roomler/config.toml"
MACOS_DAEMON_MARKER="/etc/roomler/enable-daemon"
# The daemon inside the frozen bundle (its name keys the macOS TCC grants —
# see install_daemon_macos). Both halves need it: the privileged one checks
# the .pkg put it there, the user one kickstarts what runs from it.
MACOS_DAEMON_BIN="/Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd"
DAEMON_TOKEN=""
# FR-43 P3d — `--one-row`: the Mac's root half alone holds the enrollment (see
# install_macos_one_row). Since the operator's flip (2026-11-19) it is also the
# DEFAULT for a Mac that is not enrolled yet (macos_default_layout); a Mac that
# is enrolled keeps its layout. --per-user is the per-user half alone, the
# layout a Mac got from this script before the flip.
ONE_ROW=0
ONE_ROW_BY_DEFAULT=0
PER_USER=0
# What macos_root_layout read (none / one-row / own-row), and why the default
# kept a Mac off one row (own-row / per-user / no-credential), for the NOTE.
ROOT_LAYOUT=""
MACOS_KEPT=""
NO_ENROLL=0
# FR-27 — the Linux desktop companion. Empty = decide by probing for a
# graphical session; --desktop / --no-desktop force it either way.
DESKTOP=""
# FR-97 P6d — `--uninstall [--keep-config]` removes what this script, or a
# package, installed. It takes no --role, and refuses one.
UNINSTALL=0
KEEP_CONFIG=0
# FR-129 B0 — the halves (see the header). Each refuses the other's
# privilege, and both refuse a token.
PRIV_STEPS=0
USER_STEPS=0
CONFIG_FROM=""
# FR-129 B1 — the keys `adopt-enrollment` takes from --config-from on top of
# a kept config (comma-separated; see place_system_config).
CONFIG_TAKE=""
# An elevated run places nothing it cannot verify: with this set, a release
# without a digest is an error where the terminal path only warns.
DIGEST_REQUIRED=0

usage() {
    sed -n '2,51p' "$0" 2>/dev/null || true
    echo "usage: install.sh --role daemon|tunnel [--server URL] [--token JWT | --pair [--pair-org SLUG]]"
    echo "                  [--name NAME] [--daemon-token JWT | --one-row | --per-user] [--system] [--download-only] [--no-enroll]"
    echo "                  [--desktop|--no-desktop]"
    echo "       install.sh --privileged-steps --role daemon [--system] [--config-from FILE]"
    echo "                  [--config-take KEYS] [--server URL] [--name NAME] [--desktop|--no-desktop]"
    echo "       install.sh --user-steps --role daemon [--system]"
    echo "       install.sh --uninstall [--keep-config]"
    echo
    echo "  --pair          Pair in the browser instead of pasting a token: prints a code and the"
    echo "                  page to type it on, waits for the approval, shows the org and the"
    echo "                  approver (name AND slug, name AND username) and asks before it"
    echo "                  enrolls. The token never touches a command line. --pair-org SLUG"
    echo "                  names the org the approval must name; with no terminal to ask on"
    echo "                  it is the only way to enroll. Daemon role only today."
    echo
    echo "  --privileged-steps / --user-steps"
    echo "                  The two halves of a daemon install, for a GUI that elevates ONCE"
    echo "                  through the desktop's own prompt and runs the rest as the person."
    echo "                  Neither takes a token: enroll in your own process between them."
    echo "                  --config-from FILE hands the privileged half a system-scope config"
    echo "                  (Linux --system; on macOS it also requests the root half). A config"
    echo "                  already there keeps its operator settings (the daemon folds the new"
    echo "                  enrollment in); --config-take KEYS copies those keys from FILE anyway."
    echo "                  On macOS --privileged-steps --one-row --config-from FILE places a"
    echo "                  one-row Mac's root config before the package, and has no user half."
    echo
    echo "  --uninstall     Remove every Roomler part on this machine — the daemon, the"
    echo "                  companion, the tunnel CLI — however it was installed (this"
    echo "                  script, a package, the tarball). Each service is stopped through"
    echo "                  its manager first: its clean stop takes back the routes and the"
    echo "                  DNS steer it set. Then the programs, then the config, which"
    echo "                  holds the device's credential. --keep-config keeps the config."
    echo "                  Then remove the device in the dashboard: that revokes it."
    echo
    echo "  --desktop       Linux only. Force the roomler-desktop companion on or off."
    echo "                  Default: installed when a graphical session is detected. It is"
    echo "                  the device's on-screen consent prompt, so a host set to"
    echo "                  'Prompt on host' without it cannot ask anybody."
    echo
    echo "  --one-row       macOS. The DEFAULT for a Mac that is not enrolled yet: ONE token"
    echo "                  (or one --pair approval), ONE device: the root LaunchDaemon holds"
    echo "                  the enrollment, runs the overlay, and serves the screen through a"
    echo "                  worker it starts in the login session, which holds none. The"
    echo "                  package, the root half's enrollment, then the package again: its"
    echo "                  guard removes the per-user LaunchAgent. On a Mac that is one row"
    echo "                  already it only updates the package (no token needed). Without the"
    echo "                  flag, a Mac that is enrolled already keeps its layout; with it, a"
    echo "                  Mac whose per-user half is enrolled becomes one row (delete its old"
    echo "                  row afterwards). An enrolled two-row Mac becomes one row with:"
    echo "                  sudo roomlerd one-row"
    echo
    echo "  --daemon-token  macOS only. TWO rows: the per-user half and the root half, each"
    echo "                  its own device. A per-user LaunchAgent does screen capture and"
    echo "                  input (they only work inside a GUI login session) and a root"
    echo "                  LaunchDaemon the overlay (creating a utun needs root). They cannot"
    echo "                  share one enrollment — the hub keys on the device id, and the"
    echo "                  second connection displaces the first — so this takes a SECOND"
    echo "                  single-use enrollment token. Not with --one-row."
    echo
    echo "  --per-user      macOS only. The per-user half alone: screen sharing, no overlay"
    echo "                  mesh and no root service. The layout this script gave a Mac before"
    echo "                  one row became the default, for a person who wants no root daemon"
    echo "                  on their Mac. The package still needs sudo."
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
        --role) ROLE="$2"; shift 2 ;;
        --server) SERVER="$2"; shift 2 ;;
        --token) TOKEN="$2"; shift 2 ;;
        --pair) PAIR=1; shift ;;
        --pair-org) PAIR_ORG="$2"; shift 2 ;;
        --name) NAME="$2"; shift 2 ;;
        --daemon-token) DAEMON_TOKEN="$2"; shift 2 ;;
        --one-row) ONE_ROW=1; shift ;;
        --per-user) PER_USER=1; shift ;;
        --system) SYSTEM=1; shift ;;
        --download-only) DOWNLOAD_ONLY=1; shift ;;
        --no-enroll) NO_ENROLL=1; shift ;;
        --desktop) DESKTOP=1; shift ;;
        --no-desktop) DESKTOP=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --keep-config) KEEP_CONFIG=1; shift ;;
        --privileged-steps) PRIV_STEPS=1; shift ;;
        --user-steps) USER_STEPS=1; shift ;;
        --config-from) CONFIG_FROM="$2"; shift 2 ;;
        --config-take) CONFIG_TAKE="$2"; shift 2 ;;
        -h|--help) usage ;;
        *) echo "unknown flag: $1" >&2; usage ;;
    esac
done

if [ "$UNINSTALL" = 1 ]; then
    # It removes every Roomler part on this machine, so a --role would read as
    # "only this part" and remove more than was asked: refuse it, with the rest
    # of the install options.
    if [ -n "$ROLE" ] || [ -n "$TOKEN" ] || [ -n "$DAEMON_TOKEN" ] || [ "$SYSTEM" = 1 ] ||
        [ "$DOWNLOAD_ONLY" = 1 ] || [ "$NO_ENROLL" = 1 ] || [ -n "$DESKTOP" ] ||
        [ "$PRIV_STEPS" = 1 ] || [ "$USER_STEPS" = 1 ] || [ -n "$CONFIG_FROM" ] || [ -n "$CONFIG_TAKE" ] ||
        [ "$PAIR" = 1 ] || [ -n "$PAIR_ORG" ]; then
        echo "error: --uninstall removes every Roomler part on this machine and takes no install options (only --keep-config)" >&2
        exit 1
    fi
else
    if [ "$KEEP_CONFIG" = 1 ]; then
        echo "error: --keep-config applies to --uninstall only" >&2
        exit 1
    fi
    case "$ROLE" in
        daemon|tunnel) ;;
        "") echo "error: --role daemon|tunnel is required" >&2; usage ;;
        *) echo "error: unknown role '$ROLE' (expected daemon|tunnel)" >&2; exit 1 ;;
    esac
fi

OS="$(uname -s)"
case "$OS" in
    Linux|Darwin) ;;
    *) echo "error: unsupported OS '$OS' — use install.ps1 on Windows" >&2; exit 1 ;;
esac

if [ "$SYSTEM" = 1 ] && { [ "$ROLE" != daemon ] || [ "$OS" != Linux ]; }; then
    echo "error: --system applies to '--role daemon' on Linux only (on macOS the root half comes with the default, one row, or with --daemon-token, two rows; the tunnel role installs a CLI, not a service)" >&2
    exit 1
fi

if [ -n "$DAEMON_TOKEN" ] && { [ "$ROLE" != daemon ] || [ "$OS" != Darwin ]; }; then
    echo "error: --daemon-token applies to '--role daemon' on macOS only" >&2
    exit 1
fi

# FR-43 P3d — `--one-row`: one token, one device row. Refused here, before
# anything is downloaded, wherever it cannot mean that. Whether the Mac needs a
# token is install_macos_one_row's question: one that is one row already only
# updates its package.
if [ "$ONE_ROW" = 1 ]; then
    if [ "$ROLE" != daemon ] || [ "$OS" != Darwin ]; then
        echo "error: --one-row applies to '--role daemon' on macOS only: only a Mac has a root half and a person's half to make one row of" >&2
        exit 1
    fi
    if [ -n "$DAEMON_TOKEN" ]; then
        echo "error: --one-row enrolls ONE row from one token, and --daemon-token is the second token of a two-row install: pass one of them" >&2
        exit 1
    fi
    # FR-141 P2 — the setup wizard's one-row form is the privileged half alone
    # (install_macos_one_row_half): it places the root config the wizard
    # enrolled, and there is no user half to run after it.
    if [ "$USER_STEPS" = 1 ]; then
        echo "error: a one-row Mac has no user half: its root service starts the screen worker, so run only --privileged-steps --one-row --config-from FILE" >&2
        exit 1
    fi
    if [ "$PRIV_STEPS" = 1 ] && [ -z "$CONFIG_FROM" ]; then
        echo "error: --privileged-steps --one-row places the root config its caller enrolled: pass --config-from FILE" >&2
        exit 1
    fi
    # Only the half places a config: on the terminal route --config-take meets
    # the refusals every install gets (--config-from belongs to the half).
    if [ "$PRIV_STEPS" = 1 ] && [ -n "$CONFIG_TAKE" ]; then
        echo "error: --one-row places the root config whole and folds nothing into it: run it without --config-take" >&2
        exit 1
    fi
    if [ "$NO_ENROLL" = 1 ]; then
        echo "error: --one-row enrolls the root half as this Mac's one row; it cannot be combined with --no-enroll" >&2
        exit 1
    fi
fi

# FR-43 — `--per-user`: the per-user half alone, the layout this script gave a
# Mac before one row became the default. Refused wherever it cannot mean that.
if [ "$PER_USER" = 1 ]; then
    if [ "$ROLE" != daemon ] || [ "$OS" != Darwin ]; then
        echo "error: --per-user applies to '--role daemon' on macOS only (on Linux the per-user install is the default, and --system the root one)" >&2
        exit 1
    fi
    if [ "$ONE_ROW" = 1 ] || [ -n "$DAEMON_TOKEN" ]; then
        echo "error: --per-user installs the per-user half alone, and --one-row and --daemon-token each install the root half: pass one of them" >&2
        exit 1
    fi
    if [ "$PRIV_STEPS" = 1 ] || [ "$USER_STEPS" = 1 ]; then
        echo "error: --per-user is this script's terminal install: the halves a GUI runs (--privileged-steps, --user-steps) take their layout from the GUI" >&2
        exit 1
    fi
fi

# ─── FR-129 A4: --pair ──────────────────────────────────────────────────────
#
# One enrollment, two ways to its token: a pasted --token, or a pairing the
# daemon runs on this terminal (`roomlerd enroll --pair`). The pairing is the
# daemon's own process end to end — the code, the poll, the "Join …?" question
# on /dev/tty, the enroll — so no token reaches a command line here either.
if [ "$PAIR" = 1 ] && [ "$UNINSTALL" != 1 ]; then
    if [ -n "$TOKEN" ]; then
        echo "error: --pair and --token are two ways to the same enrollment: pass one of them" >&2
        exit 1
    fi
    if [ "$NO_ENROLL" = 1 ]; then
        echo "error: --pair enrolls; it cannot be combined with --no-enroll" >&2
        exit 1
    fi
    if [ "$ROLE" != daemon ]; then
        echo "error: --pair is for '--role daemon' today: the roomler CLI has no --pair yet, so a tunnel client pairs in the roomler-setup wizard or enrolls with --token <tunnel-enrollment-jwt>" >&2
        exit 1
    fi
    if [ -n "$DAEMON_TOKEN" ]; then
        # The root half is its own enrollment on two rows (FR-43). One
        # approval for the whole Mac is the default one row; a paired per-user
        # half gets its root half from a second pairing run as root, which the
        # per-user install prints.
        echo "error: --pair with --daemon-token would pair the per-user half and leave the root half a second enrollment: for one row from one approval, leave --daemon-token out (a Mac not enrolled yet pairs as one row by default); for two rows, pass --token <jwt> --daemon-token <second-jwt>." >&2
        exit 1
    fi
elif [ -n "$PAIR_ORG" ] && [ "$UNINSTALL" != 1 ]; then
    echo "error: --pair-org applies to --pair only" >&2
    exit 1
fi
# The slug as the admin UI makes it. The daemon matches it byte for byte, so
# this only catches an org's display name typed in its place before anybody
# approves anything. The class is spelled out: a range like a-z follows the
# locale's collation in some shells and can let capitals through.
case "$PAIR_ORG" in
    *[!abcdefghijklmnopqrstuvwxyz0123456789-]*)
        echo "error: --pair-org takes the org's slug (lowercase letters, digits and dashes), got '$PAIR_ORG'" >&2
        exit 1
        ;;
esac

# ─── FR-129 B0: the halves ──────────────────────────────────────────────────
#
# A GUI elevates ONCE, through the desktop's own prompt, for exactly the steps
# that need root, and runs the rest as the person. Each half therefore refuses
# the other's privilege, and both refuse a token: the enroll happens in the
# caller's own process between them. A missing digest fails the privileged
# half CLOSED — root installs nothing it cannot verify.
half_err() { echo "error: $*" >&2; exit 1; }
if [ "$PRIV_STEPS" = 1 ] || [ "$USER_STEPS" = 1 ]; then
    if [ "$PRIV_STEPS" = 1 ] && [ "$USER_STEPS" = 1 ]; then
        half_err "--privileged-steps and --user-steps are one half each: run them one at a time"
    fi
    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        half_err "--download-only is the terminal path's dry run; a half is never a dry run"
    fi
    if [ "$ROLE" != daemon ]; then
        half_err "the halves exist for '--role daemon' only (a GUI installs the tunnel CLI itself)"
    fi
    if [ -n "$TOKEN" ] || [ -n "$DAEMON_TOKEN" ]; then
        half_err "a half never takes a token — enroll in your own process between the halves (a token on a command line is readable by every process on the host)"
    fi
    if [ "$PAIR" = 1 ]; then
        half_err "a half never pairs — pair and enroll in your own process between the halves, as the wizard does (FR-129 A3)"
    fi
    if [ "$PRIV_STEPS" = 1 ]; then
        if [ "$(id -u)" != 0 ]; then
            half_err "--privileged-steps needs root: run it under pkexec, osascript 'with administrator privileges', or sudo"
        fi
        DIGEST_REQUIRED=1
    else
        if [ "$(id -u)" = 0 ]; then
            half_err "--user-steps runs as the person whose session the daemon joins, never as root"
        fi
        [ -z "$CONFIG_FROM" ] || half_err "--config-from belongs to --privileged-steps"
    fi
elif [ -n "$CONFIG_FROM" ]; then
    half_err "--config-from applies to --privileged-steps only"
fi
if [ -n "$CONFIG_FROM" ]; then
    if [ "$OS" = Linux ] && [ "$SYSTEM" != 1 ]; then
        half_err "on Linux --config-from is the SYSTEM unit's config and needs --system (a per-user daemon's config is written by the enroll in the caller's own process, as the person)"
    fi
    [ -s "$CONFIG_FROM" ] || half_err "--config-from: $CONFIG_FROM is not a readable, non-empty file"
fi
if [ -n "$CONFIG_TAKE" ]; then
    [ -n "$CONFIG_FROM" ] || half_err "--config-take applies with --config-from only"
    # Key names only: they become arguments of the daemon's own verb.
    case "$CONFIG_TAKE" in
        *[!a-z0-9_,]*) half_err "--config-take: keys are lowercase config key names, comma-separated (got '$CONFIG_TAKE')" ;;
    esac
fi

# ─── who is the desktop user? ───────────────────────────────────────────────
#
# On macOS the per-user half is a LaunchAgent in the console user's `gui/<uid>`
# domain, and its config comes from that user's HOME. So the enroll has to run
# AS that user — not as whoever invoked the script.
#
# This matters because running the whole one-liner under `sudo` is the natural
# thing to do (the script calls `sudo` internally for `installer`, so people
# reasonably front-load it), and it used to break the install silently:
# macOS sudoers carries `env_keep += "HOME"`, so the enroll wrote the config to
# the user's own path but owned root:wheel 0600 — and the uid-501 LaunchAgent
# then hit EACCES on every start, relaunched under KeepAlive, and logged to a
# file in /tmp nothing points at. With `sudo -i` it is worse but louder: the
# config lands in /var/root and the LaunchAgent's path simply does not exist.
# Either way the user sees "it didn't start as a service".
#
# `stat -f %Su /dev/console` is the same idiom the pkg postinstall uses to
# place the plist, so the two agree by construction.
CONSOLE_USER=""
CONSOLE_UID=""
# An uninstall must also work on a Mac nobody is signed in to (a headless
# Mac with only the root half): it reads the console user itself.
if [ "$OS" = Darwin ] && [ "$UNINSTALL" != 1 ]; then
    CONSOLE_USER="$(stat -f "%Su" /dev/console 2>/dev/null || echo "")"
    if [ -z "$CONSOLE_USER" ] || [ "$CONSOLE_USER" = root ]; then
        echo "error: no GUI session is logged in (console user is '${CONSOLE_USER:-unknown}')." >&2
        echo "       On macOS roomlerd runs inside a login session — screen capture and input" >&2
        echo "       do not work from a LaunchDaemon. Log in on the Mac and re-run this." >&2
        exit 1
    fi
    CONSOLE_UID="$(id -u "$CONSOLE_USER")"
    if [ "$(id -u)" = 0 ]; then
        printf '==> %s\n' "running as root — the console user is '$CONSOLE_USER' (uid $CONSOLE_UID): the screen is served from their session"
    fi
fi

STAGE="$(mktemp -d /tmp/roomler-install.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT

say()  { printf '==> %s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }

# Verify a file against a "sha256:<hex>" digest (GitHub asset format).
# Soft-skips when the digest is empty (older releases lack it) — except in a
# privileged half (FR-129 B0), where DIGEST_REQUIRED makes it an error: a GUI
# that elevated to root must not place a package nothing vouches for.
verify_sha256() {
    file="$1"; digest="$2"
    if [ -z "$digest" ]; then
        if [ "$DIGEST_REQUIRED" = 1 ]; then
            echo "error: no sha256 digest published for $(basename "$file") — an elevated install places nothing it cannot verify (the terminal path only warns here)" >&2
            exit 1
        fi
        warn "no sha256 digest published for $(basename "$file") — skipping verification"
        return 0
    fi
    want="$(printf '%s' "$digest" | sed 's/^sha256://')"
    if command -v sha256sum >/dev/null 2>&1; then
        got="$(sha256sum "$file" | awk '{print $1}')"
    else
        got="$(shasum -a 256 "$file" | awk '{print $1}')"
    fi
    if [ "$got" != "$want" ]; then
        echo "error: sha256 mismatch for $file (got $got, want $want)" >&2
        exit 1
    fi
    say "sha256 verified: $(basename "$file")"
}

# Extract "browser_download_url" / "digest" for the first asset whose name
# matches a suffix pattern, from the compact JSON our API emits. grep-based
# so the script has NO jq/python dependency; the serde output has no
# whitespace inside objects, which keeps this reliable.
asset_field_for() {
    json_file="$1"; name_pattern="$2"; field="$3"
    # Objects are comma-separated; split them onto lines first so one
    # grep can anchor name + field within a single asset object.
    tr '{' '\n' < "$json_file" \
        | grep '"name":"[^"]*'"$name_pattern"'"' \
        | grep -o '"'"$field"'":"[^"]*"' \
        | head -n 1 \
        | sed 's/^"'"$field"'":"//; s/"$//'
}

download() {
    url="$1"; out="$2"
    say "downloading $(basename "$out")"
    curl -fsSL -o "$out" "$url"
}

# FR-129 A4 — how the dry run spells the enroll's credential.
enroll_cred_hint() {
    if [ "$PAIR" = 1 ]; then
        printf '%s' "--pair${PAIR_ORG:+ --pair-org $PAIR_ORG}"
    else
        printf '%s' "--token <token>"
    fi
}

# ─── daemon role ────────────────────────────────────────────────────────────

# A tarball install up to 0.4.126 left these owned by the CI builder (uid
# 1001): the directories the archive carried, and the files it put in them.
# Put root back, PARENT BEFORE CHILD. Once a parent is root's, nothing below it
# can be swapped under this loop, and a symlink or a non-directory where a
# directory belongs stops the descent there.
# The mode the distribution's own package records for a path. Fedora ships
# /usr/bin and /usr/lib 0555, and an archive that rewrote them left 0755. With
# no package database, the repair only takes write away from group and others.
packaged_mode() {
    command -v rpm >/dev/null 2>&1 || return 0
    # ⚠️ For a path no package owns, `rpm -qf` prints "file … is not owned by
    # any package" on STDOUT and exits 1. Measured: without these two guards
    # the repair took "file" for a mode.
    rpm -qf "$1" >/dev/null 2>&1 || return 0
    rpm -qf --qf '[%{FILEMODES:octal} %{FILENAMES}\n]' "$1" 2>/dev/null \
        | awk -v p="$1" '$2 == p && $1 ~ /^[0-7]+$/ { print substr($1, length($1) - 3); exit }'
}

repair_tarball_owners() {
    skip=""
    # RETIRED-NAME-ANCHOR(4): usr/lib/roomler-agent is the binary's RPATH and
    # usr/share/doc/roomler-agent the payload's doc dir: what the tarball puts.
    for d in /usr /usr/bin /usr/lib /usr/lib/roomler-agent /usr/lib/systemd \
             /usr/lib/systemd/system /usr/lib/systemd/user /usr/share \
             /usr/share/doc /usr/share/doc/roomler-agent; do
        for s in $skip; do case "$d" in "$s"/*) continue 2 ;; esac; done
        if [ -L "$d" ] || { [ -e "$d" ] && [ ! -d "$d" ]; }; then
            warn "$d is not a plain directory; leaving it and everything below it"
            skip="$skip $d"
            continue
        fi
        [ -d "$d" ] || continue
        owner="$(stat -c %u:%g "$d")" || { skip="$skip $d"; continue; }
        [ "$owner" = "0:0" ] && continue
        mode="$(packaged_mode "$d")"
        warn "repairing $d: owned by $owner since an earlier tarball install; restoring root:root${mode:+, mode $mode}"
        if [ -n "$mode" ]; then
            as_root chown -h root:root "$d" && as_root chmod "$mode" "$d" || skip="$skip $d"
        else
            as_root chown -h root:root "$d" && as_root chmod go-w "$d" || skip="$skip $d"
        fi
    done
    # RETIRED-NAME-ANCHOR(3): the same two payload dirs, for the files in them.
    for f in /usr/bin/roomlerd /usr/bin/roomler /usr/lib/roomler-agent/* \
             /usr/lib/systemd/system/roomlerd.service /usr/lib/systemd/user/roomler.service \
             /usr/share/doc/roomler-agent/README.Debian; do
        { [ -f "$f" ] && [ ! -L "$f" ]; } || continue
        owner="$(stat -c %u:%g "$f")" || continue
        [ "$owner" = "0:0" ] && continue
        warn "repairing $f: owned by $owner; restoring root:root"
        as_root chown -h root:root "$f" && as_root chmod go-w "$f"
    done
}

# FR-96 — the update half of a per-user install. A per-user daemon runs as the
# user and cannot write /usr, so its updates come from a ROOT one-shot helper
# in the package, roomler-update.service, woken by roomler-update.timer
# (boot + every 6 h) and roomler-update.path (the file a pushed update
# touches); since FR-96 P5 the package's postinst enables both at its first
# configure, this script ONLY when this release's daemon lists `step-aside`
# in its `update-helper --capabilities`: else two updaters would race. The
# words are pinned by `the_capabilities_are_the_words_install_sh_matches`.
# ⚠️ Every branch here ends in a construct that returns 0: under `set -e` a
# function whose last command fails would abort the whole install.
enable_update_helper() {
    if ! /usr/bin/roomlerd update-helper --capabilities </dev/null 2>/dev/null | grep -qx 'step-aside'; then
        say "NOTE: this release's daemon cannot hand its updates to the root helper yet, and a per-user daemon cannot install them itself (writing /usr needs root). Re-run this script after the next release, or use --system."
        return 0
    fi
    say "enabling the root update helper (roomler-update.timer + .path — sudo): this daemon's updates install unattended, as root"
    as_root systemctl daemon-reload || true
    if as_root systemctl enable --now roomler-update.timer roomler-update.path; then
        if [ -e /etc/roomler/disable-auto-update ]; then
            say "NOTE: /etc/roomler/disable-auto-update is set: the helper honours it and installs nothing until it is removed"
        fi
    else
        warn "could not enable roomler-update.timer/.path; this daemon's updates stay manual"
    fi
}

# A system install's root daemon installs its own updates, so a helper left
# enabled by an earlier per-user install would race it: one updater per host.
disable_update_helper() {
    for u in roomler-update.timer roomler-update.path; do
        if systemctl is-enabled --quiet "$u" 2>/dev/null; then
            say "disabling $u: this system install's root daemon installs its own updates"
            as_root systemctl disable --now "$u" || warn "could not disable $u"
        fi
    done
}

# Whether the helper is on, by the daemon's own test: one of these enable links
# leads to a unit file (`UPDATE_HELPER_ENABLE_LINKS` in updater.rs; a unit test
# pins the list, so the two cannot disagree about who installs).
helper_on() {
    for l in /etc/systemd/system/paths.target.wants/roomler-update.path \
             /etc/systemd/system/timers.target.wants/roomler-update.timer \
             /run/systemd/system/paths.target.wants/roomler-update.path \
             /run/systemd/system/timers.target.wants/roomler-update.timer; do
        [ -e "$l" ] && return 0
    done
    return 1
}

# A re-run finds the per-user daemon already running: on its OLD image, under
# its old unit's sandbox, and with the answer it gave AT ITS START to who
# installs its updates (FR-96 P2a). It is restarted here only when it needs a
# restart and nothing else will give it one:
#   - the same version, and the helper was just turned on: only a restart
#     decides again, and FR-96 P2b does not restart onto the same version;
#   - another version, on a daemon older than P2b. A P2b daemon (it lists
#     `restart-on-replace`; the RUNNING image is asked, through /proc) restarts
#     onto a new version by itself once nothing it serves would be cut, and
#     decides again then.
# The same version with the same helper needs nothing, and a binary that does
# not answer `--version` is never restarted onto (P2b's own rule).
restart_old_user_daemon() {
    pid="$1"; helper_changed="$2"
    case "$pid" in ''|0) return 0 ;; esac
    installed="$(/usr/bin/roomlerd --version </dev/null 2>/dev/null || true)"
    if [ -z "$installed" ]; then
        warn "/usr/bin/roomlerd --version did not answer; leaving the running daemon (pid $pid) as it is"
        return 0
    fi
    running="$("/proc/$pid/exe" --version </dev/null 2>/dev/null || true)"
    if [ "$running" = "$installed" ]; then
        if [ "$helper_changed" = 0 ]; then
            say "the running daemon (pid $pid) already runs $(printable_version "${installed#roomlerd }"): nothing to restart"
            return 0
        fi
        why="the root update helper was just turned on, and the daemon decides at its start who installs its updates"
    elif "/proc/$pid/exe" update-helper --capabilities </dev/null 2>/dev/null | grep -qx 'restart-on-replace'; then
        say "the running daemon (pid $pid) restarts onto $(printable_version "${installed#roomlerd }") by itself, once nothing it serves would be cut"
        return 0
    else
        rv="${running:+$(printable_version "${running#roomlerd }")}"
        why="it runs ${rv:-an unknown version}, which cannot restart onto a new binary by itself"
    fi
    say "restarting the running daemon (pid $pid): $why (a remote or SSH session to this device drops for a few seconds)"
    systemctl --user restart roomler.service || warn "could not restart roomler.service; it runs the new binary from its next start"
}

install_daemon_linux() {
    releases="$STAGE/releases.json"
    say "resolving the latest roomlerd release from $SERVER"
    curl -fsSL -o "$releases" "$SERVER/api/agent/latest-release"

    # Two axes, same rules as the agent's own updater
    # (docs/linux-self-update.md): the arch we are running, and a format this
    # host can actually install. A .deb needs dpkg/apt — on Fedora / RHEL /
    # SUSE / Arch it downloads and then fails — so those hosts take the
    # self-contained tarball.
    case "$(uname -m)" in
        x86_64|amd64)   arch=x86_64 ;;
        aarch64|arm64)  arch=aarch64 ;;
        *) echo "error: unsupported Linux architecture $(uname -m)" >&2; exit 1 ;;
    esac
    if command -v dpkg >/dev/null 2>&1 || command -v apt-get >/dev/null 2>&1; then
        fmt=deb
    else
        fmt=tar.gz
    fi
    say "host: linux/$arch, installing the .$fmt"

    pattern="${arch}-unknown-linux-gnu\\.${fmt}"
    url="$(asset_field_for "$releases" "$pattern" browser_download_url)"
    digest="$(asset_field_for "$releases" "$pattern" digest)"
    if [ -z "$url" ] && [ "$fmt" = deb ]; then
        # A Debian host whose .deb is missing still installs via the tarball
        # rather than treating an absent artifact as a dead end.
        say "no .deb for ${arch} in this release — falling back to the tarball"
        fmt=tar.gz
        pattern="${arch}-unknown-linux-gnu\\.tar\\.gz"
        url="$(asset_field_for "$releases" "$pattern" browser_download_url)"
        digest="$(asset_field_for "$releases" "$pattern" digest)"
    fi
    [ -n "$url" ] || { echo "error: no linux/${arch} .${fmt} asset in the latest roomlerd release" >&2; exit 1; }
    name_release "$releases" "$pattern"
    deb="$STAGE/roomlerd.${fmt}"
    download "$url" "$deb"
    verify_sha256 "$deb" "$digest"

    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        if [ "$fmt" = deb ]; then
            say "download-only: would run: sudo dpkg -i $deb"
        else
            say "download-only: would run: sudo tar -xzf $deb --strip-components=1 -C /"
        fi
        if [ "$SYSTEM" = 1 ]; then
            say "download-only: would run: sudo roomlerd --config $SYSTEM_CONFIG enroll --server $SERVER $(enroll_cred_hint) --name $NAME"
            say "download-only: would run: sudo systemctl disable --now roomler-update.timer roomler-update.path (only if a per-user install left them enabled)"
            say "download-only: would run: sudo systemctl enable --now roomlerd.service"
        else
            say "download-only: would run: roomlerd enroll --server $SERVER $(enroll_cred_hint) --name $NAME"
            say "download-only: would run: sudo systemctl enable --now roomler-update.timer roomler-update.path (when the release's daemon lists step-aside)"
            say "download-only: would run: systemctl --user enable --now roomler.service"
        fi
        return 0
    fi

    if [ "$fmt" = deb ]; then
        say "installing the roomlerd daemon (.deb — sudo required)"
        deb_install "$deb" || {
            echo "error: the daemon package did not install: apt could not fetch its dependencies (see above)" >&2
            exit 1
        }
    else
        say "installing the roomlerd daemon (tarball — sudo required)"
        # --strip-components=1 drops the versioned prefix dir so the payload
# RETIRED-NAME-ANCHOR: usr/lib/roomler-agent is baked into the binary as an
# RPATH — the directory name cannot move without a relink.
        # lands at /usr/bin, /usr/lib/roomler-agent, /usr/lib/systemd/…
        # (identical to what the .deb installs). On a FIRST install there are
        # no operator-edited units to protect, so unpacking wholesale is fine;
        # the agent's own updater is the path that preserves them on upgrade.
        # ⚠️ --no-same-owner --no-overwrite-dir. GNU tar running as root
        # restores each entry's owner from the archive, and applies a
        # directory entry's metadata to a directory that already exists.
        # Tarballs up to 0.4.126 carried their directories with the CI
        # builder's uid (1001), so this one line made /usr, /usr/bin and
        # /usr/lib the property of whichever local account held that uid.
        as_root tar --no-same-owner --no-overwrite-dir -xzf "$deb" --strip-components=1 -C /
        as_root test -x /usr/bin/roomlerd || { echo "error: tarball did not install /usr/bin/roomlerd" >&2; exit 1; }
        repair_tarball_owners
    fi

    # The terminal path enrolls here, between the package and the unit. A
    # privileged half never does: the token stays in the caller's process,
    # which enrolls between the halves (FR-129 B0).
    [ "$PRIV_STEPS" = 1 ] || enroll_daemon /usr/bin/roomlerd

    if [ "$SYSTEM" = 1 ]; then
        [ -z "$CONFIG_FROM" ] || place_system_config "$SYSTEM_CONFIG" /usr/bin/roomlerd
        disable_update_helper
        say "enabling the systemd SYSTEM unit (root: self-update, the overlay TUN, and the desktop of the person on screen)"
        as_root systemctl daemon-reload || true
        if [ -n "$CONFIG_FROM" ] && as_root systemctl is-active --quiet roomlerd.service; then
            # FR-129 B1 — `enable --now` leaves an ACTIVE unit exactly as it
            # is, so on a reinstall the running root daemon would keep its
            # previous config in memory while the placed one waits for the
            # next boot. The placed config is the one to run: restart onto it.
            say "the root daemon is running — restarting it onto the placed config (a remote or SSH session to this device drops for a few seconds)"
            as_root systemctl enable roomlerd.service
            as_root systemctl restart roomlerd.service
        else
            as_root systemctl enable --now roomlerd.service
        fi
        say "daemon status: $(as_root systemctl is-active roomlerd.service || true)"
        say "logs: sudo journalctl -u roomlerd.service -f"
    else
        # FR-96 — the helper FIRST: the daemon decides once, at its start,
        # whether it or the helper installs its updates.
        helper_before=0; helper_on && helper_before=1
        enable_update_helper
        helper_after=0; helper_on && helper_after=1
        helper_changed=0; [ "$helper_before" = "$helper_after" ] || helper_changed=1
        # The user unit is the user half: the terminal path runs it now, as
        # the person who invoked it; a privileged half leaves it to
        # `--user-steps`, run as the person once they have enrolled.
        [ "$PRIV_STEPS" = 1 ] || enable_user_unit "$helper_changed"
    fi
}

# The user half of a per-user Linux install: the person's own systemd unit, on
# the person's own bus — what the terminal path runs right after the enroll,
# and what `--user-steps` runs as the person once a privileged half has placed
# the package.
enable_user_unit() {
    helper_changed="$1"
    [ -x /usr/bin/roomlerd ] || { echo "error: /usr/bin/roomlerd is not installed — run the privileged steps first" >&2; exit 1; }
    say "enabling the systemd user unit (autostart, this login session's user)"
    old_pid="$(systemctl --user show -p MainPID --value roomler.service 2>/dev/null || true)"
    systemctl --user daemon-reload || true
    systemctl --user enable --now roomler.service
    restart_old_user_daemon "$old_pid" "$helper_changed"
    say "daemon status: $(systemctl --user is-active roomler.service || true)"
    # `id -un`, not $USER: nothing sets USER in a container or a service,
    # and under `set -u` this last line then failed an install that had
    # worked (found by the FR-97 P6d cells).
    say "NOTE: on a headless host, run 'sudo loginctl enable-linger $(id -un)' so the user unit runs without an open session."
}

# FR-129 B0 — `--user-steps` on Linux.
user_steps_linux() {
    if [ "$SYSTEM" = 1 ]; then
        say "a --system install has no user half: the privileged steps enabled the root unit"
        return 0
    fi
    # The privileged half ran in another process, so whether it turned the
    # update helper on just now cannot be known here. A daemon already running
    # beside an enabled helper is therefore restarted, so it decides again at
    # its start who installs its updates (FR-96 P2a); a first install has no
    # daemon to restart and loses nothing.
    helper_changed=0; helper_on && helper_changed=1
    enable_user_unit "$helper_changed"
}

# FR-129 B0 — the one step that needs root AND the token. A SYSTEM-scope
# enroll writes a root-owned config (the Linux system unit's, the macOS root
# half's). The halves keep the token in the caller's process, so the caller
# enrolls into a private file of its own and the privileged half places that
# file where the root daemon reads it: root-owned, 0600, as `roomlerd enroll`
# writes it. The source file is the caller's to shred.
#
# FR-129 B1 (#2338) — a config already at the target is the device's operator
# state (the mesh, its routes, its lock policy, secondary orgs …), and the
# person running the wizard cannot read it to merge it: it is root's. So the
# merge runs HERE, as root, through the daemon this half just installed:
# `roomlerd adopt-enrollment` folds the new identity into the existing config
# exactly as `roomlerd enroll` does for a config it can read, and
# `--config-take` copies the keys the person set by hand in the wizard. A
# daemon too old for the verb (a self-hosted server pinning an older release)
# gets the B0 placement — the old config kept beside as `.prev` — and says so.
#   place_system_config <target> <daemon-binary>
place_system_config() {
    target="$1"; daemon_bin="$2"
    grp=root; [ "$OS" = Darwin ] && grp=wheel
    if [ -f "$target" ] && "$daemon_bin" adopt-enrollment --help </dev/null >/dev/null 2>&1; then
        say "a config already exists at $target — folding the new enrollment into it (operator settings kept)"
        take_args=""
        if [ -n "$CONFIG_TAKE" ]; then
            for k in $(printf '%s' "$CONFIG_TAKE" | tr ',' ' '); do take_args="$take_args --take $k"; done
        fi
        # shellcheck disable=SC2086
        if "$daemon_bin" --config "$target" adopt-enrollment --from "$CONFIG_FROM" $take_args </dev/null; then
            return 0
        fi
        warn "the daemon could not fold the enrollment in — placing the new config instead, the old one kept as $target.prev"
    elif [ -f "$target" ]; then
        warn "this daemon cannot fold an enrollment into an existing config (no adopt-enrollment verb) — the old config is kept as $target.prev and its settings do NOT carry over"
    fi
    if [ -f "$target" ]; then
        say "keeping the existing config as $target.prev"
        mv -f "$target" "$target.prev"
    fi
    say "placing the enrolled config at $target (root-owned, 0600)"
    mkdir -p "$(dirname "$target")"
    install -m 600 -o root -g "$grp" "$CONFIG_FROM" "$target"
}

install_daemon_macos() {
    releases="$STAGE/releases.json"
    say "resolving the latest roomlerd release from $SERVER"
    curl -fsSL -o "$releases" "$SERVER/api/agent/latest-release"
    url="$(asset_field_for "$releases" 'aarch64-apple-darwin[^"]*\.pkg' browser_download_url)"
    digest="$(asset_field_for "$releases" 'aarch64-apple-darwin[^"]*\.pkg' digest)"
    [ -n "$url" ] || { echo "error: no macOS .pkg asset in the latest roomlerd release" >&2; exit 1; }
    name_release "$releases" 'aarch64-apple-darwin[^"]*\.pkg'
    pkg="$STAGE/roomlerd.pkg"
    download "$url" "$pkg"
    verify_sha256 "$pkg" "$digest"

    # The bundle is `roomlerd.app` with CFBundleExecutable `roomlerd` since
    # 0.4.41 (FR-46 P5b); ci.yml asserts this exact path in the daemon plist.
    # CFBundleIdentifier stays `com.roomler.agent` — it is what TCC attributes
    # the grants to, and it is not a retired name. The bundle rename cost one
    # re-approval per Mac, which the .pkg postinstall announces when it sweeps
    # the old bundle.
    daemon_bin="$MACOS_DAEMON_BIN"

    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        say "download-only: would run: sudo installer -pkg $pkg -target /"
        # The dry run reads nothing on the Mac, so the default's plan is the
        # one-row plan, and what an enrolled Mac does instead is said.
        if [ "$ONE_ROW" = 1 ] || { macos_layout_unnamed && { [ -n "$TOKEN" ] || [ "$PAIR" = 1 ]; }; }; then
            say "download-only: would run: sudo touch $MACOS_DAEMON_MARKER"
            say "download-only: would run: sudo $daemon_bin --config $MACOS_DAEMON_CONFIG enroll --server $SERVER $(enroll_cred_hint) --name $NAME --overlay --one-row"
            say "download-only: would run the package again: its guard removes the per-user LaunchAgent and starts the root half"
            [ "$ONE_ROW" = 1 ] || say "download-only: one row is the default for a Mac that is not enrolled yet; a Mac enrolled already keeps its layout (two rows, or the per-user half alone)"
            return 0
        fi
        say "download-only: would run: $daemon_bin enroll --server $SERVER $(enroll_cred_hint) --name $NAME"
        [ -n "$DAEMON_TOKEN" ] && say "download-only: would also enroll the privileged half at $MACOS_DAEMON_CONFIG"
        return 0
    fi

    # FR-43 — one row is the default (the operator, 2026-11-19) for a Mac that
    # is not enrolled yet, and a Mac that is enrolled keeps its layout (#971,
    # 2026-11-02: a Mac changes layout only by its person's own command). A
    # flag that names a layout skips the read.
    if macos_layout_unnamed; then
        macos_default_layout
    fi

    # FR-43 P3d — one token, one row: a sequence of its own.
    if [ "$ONE_ROW" = 1 ]; then
        if [ "$PRIV_STEPS" = 1 ]; then
            install_macos_one_row_half "$pkg" "$daemon_bin"
        else
            install_macos_one_row "$pkg" "$daemon_bin"
        fi
        return 0
    fi

    # FR-141 P2's follow-up — the wizard's two-row half (FR-129 B2) on a Mac
    # whose root config is one row already (both switches on): a one-row
    # attempt left half-placed, a one-row Mac removed with --keep-config, or one
    # whose daemon did not answer the wizard's guard in time. Its marker and
    # package run would start root as the Mac's one row and remove the per-user
    # LaunchAgent the second row needs, and the fold below keeps both switches.
    # So it stops here, as root and before either, and names the roads.
    if [ "$PRIV_STEPS" = 1 ] && [ -n "$CONFIG_FROM" ] && as_root test -f "$MACOS_DAEMON_CONFIG" \
        && root_config_says macos_supervise_gui_worker && root_config_says macos_one_row; then
        echo "error: this Mac is one row already ($MACOS_DAEMON_CONFIG): its root service holds its one row and starts the screen worker, so it takes no second row. Nothing was changed. To finish it as one row, run: curl -fsSL $SERVER/api/setup/install.sh | sh -s -- --role daemon --one-row (with no token it installs the package only). To remove it instead, run: curl -fsSL $SERVER/api/setup/install.sh | sh -s -- --uninstall" >&2
        exit 1
    fi

    # The marker has to exist BEFORE the pkg runs: the postinstall reads it to
    # decide whether to install the root LaunchDaemon, and its ABSENCE actively
    # removes a previously-installed one. Nothing in the product ever created
    # this file, which is why the privileged half was unreachable through the
    # advertised one-liner despite shipping for months.
    # A terminal requests the root half with --daemon-token; a privileged
    # half with --config-from (FR-129 B0).
    if [ -n "$DAEMON_TOKEN" ] || [ -n "$CONFIG_FROM" ]; then
        say "requesting the privileged half (root LaunchDaemon — the overlay needs root)"
        as_root mkdir -p "$(dirname "$MACOS_DAEMON_MARKER")"
        as_root touch "$MACOS_DAEMON_MARKER"
    fi

    say "installing roomlerd (.pkg — sudo required)"
    as_root installer -pkg "$pkg" -target /

    [ -x "$daemon_bin" ] || {
        echo "error: the package did not install $daemon_bin" >&2
        exit 1
    }

    macos_after_package "$daemon_bin"
}

# What follows the package on every layout but one row: the per-user half,
# then the root half when one was asked for, then the notes. A one-row install
# whose release has no one-row form falls back to this (install_macos_one_row).
macos_after_package() {
    daemon_bin="$1"
    # ── the per-user half: capture + input, inside the GUI session ──
    # The terminal path enrolls and kickstarts here; a privileged half leaves
    # both to the caller — its own enroll, then `--user-steps` as the person.
    if [ "$PRIV_STEPS" != 1 ]; then
        enroll_daemon "$daemon_bin"
        kickstart_user_agent "$CONSOLE_UID"
    fi

    # ── the privileged half: overlay/mesh, as root, its own enrollment ──
    if [ -n "$DAEMON_TOKEN" ] || [ -n "$CONFIG_FROM" ]; then
        install_macos_privileged_half "$daemon_bin"
    elif [ "$MACOS_KEPT" = own-row ]; then
        # The default found a root half that is a row of its own (two rows,
        # or P2's supervised worker on the person's enrollment): left alone.
        # #4097: a migration begun within five minutes of the person's agent
        # starting (this install restarted it) stops and puts the Mac back.
        say "NOTE: this Mac's root half is enrolled already, as a row of its own, so the Mac"
        say "      keeps its layout. To make it one row, wait five minutes after this install,"
        say "      then run: sudo roomlerd one-row (sooner, it stops and leaves the Mac as it"
        say "      was). It says its plan and asks first, and --revert puts the Mac back."
    elif [ "$PAIR" = 1 ]; then
        # FR-129 A4 — the root half is its own enrollment, so until B2 pairs
        # both halves from one approval it is paired afterwards, as root, in
        # a second run: the daemon's own process again, no token anywhere.
        say "NOTE: this Mac has the per-user half only — screen sharing works, the overlay"
        say "      mesh does not (creating a utun needs root). To add the root half, pair it"
        say "      as root afterwards (a second approval), then install its service:"
        say "        sudo $daemon_bin --config $MACOS_DAEMON_CONFIG enroll --pair --server $SERVER --name \"$NAME-daemon\" --overlay"
        say "        sudo $daemon_bin service install --as-service"
    else
        say "NOTE: this Mac has the per-user half only — screen sharing works, the overlay"
        say "      mesh does not (creating a utun needs root). Pass --daemon-token <a second"
        say "      enrollment token> to add the privileged half."
    fi
    case "$MACOS_KEPT" in
        per-user)
            say "      Its per-user half was enrolled already, so it keeps that layout. For one"
            say "      row (one device, the overlay on), run this again with --one-row and a new"
            say "      token, then delete the old row in the dashboard (Devices)."
            ;;
        no-credential)
            say "      Given --token <enrollment-jwt> or --pair, this script installs a Mac that"
            say "      is not enrolled yet as one row: one device, the overlay on."
            ;;
    esac

    [ "$PRIV_STEPS" = 1 ] || macos_permissions_notice
}

# FR-43 — no flag names this Mac's layout: the default decides it
# (macos_default_layout). --one-row, --per-user and --daemon-token name one;
# --no-enroll enrolls nothing; a half (--privileged-steps) takes the GUI's.
macos_layout_unnamed() {
    [ "$ONE_ROW" != 1 ] && [ "$PER_USER" != 1 ] && [ -z "$DAEMON_TOKEN" ] \
        && [ "$NO_ENROLL" != 1 ] && [ "$PRIV_STEPS" != 1 ] && [ -z "$CONFIG_FROM" ]
}

# FR-43 — the root half's layout, read the way the package's postinstall guard
# reads it: none (no root config), one-row (both switches), or own-row (a row
# of its own: two rows, or P2's supervised worker on the person's enrollment).
macos_root_layout() {
    if ! as_root test -f "$MACOS_DAEMON_CONFIG"; then
        echo none
    elif root_config_says macos_supervise_gui_worker && root_config_says macos_one_row; then
        echo one-row
    else
        echo own-row
    fi
}

# FR-43 — the default (the operator's flip, 2026-11-19): one row on a Mac that
# is not enrolled yet, and a Mac that is enrolled keeps its layout, call for
# call. Enrolled is the root half's config, or a per-user config with an
# enrollment: the console user's, and the caller's when that is another
# person (where enroll_daemon would enroll). A Mac that is one row already
# takes the one-row path, which then only updates the package. Nothing to
# enroll with (no --token, no --pair) installs the per-user half, as before.
macos_default_layout() {
    ROOT_LAYOUT="$(macos_root_layout)"
    case "$ROOT_LAYOUT" in
        one-row) ONE_ROW=1; ONE_ROW_BY_DEFAULT=1; return 0 ;;
        own-row) MACOS_KEPT=own-row; return 0 ;;
    esac
    if person_enrolled "$CONSOLE_USER"; then
        MACOS_KEPT=per-user
    elif [ "$(id -u)" != 0 ] && [ "$(id -u)" != "$CONSOLE_UID" ] && person_enrolled "$(id -un)"; then
        MACOS_KEPT=per-user
    elif [ -z "$TOKEN" ] && [ "$PAIR" != 1 ]; then
        MACOS_KEPT=no-credential
    else
        ONE_ROW=1
        ONE_ROW_BY_DEFAULT=1
    fi
}

# Run a command as ACCOUNT: directly when this is that account, else through
# sudo (root needs no password for it). FR-147: the layout's reads in a
# person's home run as that person, never with root's rights.
as_account() {
    acct="$1"; shift
    if [ "$(id -un)" = "$acct" ]; then "$@"; else sudo -H -u "$acct" "$@"; fi
}

# FR-43 — whether ACCOUNT's per-user config holds an enrollment, read as that
# account. The safe side is enrolled: a home that cannot be found, a sudo that
# cannot run as that account (a mistyped password, a cancel, no right to), or a
# config there that its own account cannot read keeps the Mac's layout. sudo is
# asked once, before the reads, and remembers a yes for them.
person_enrolled() {
    home="$(home_of "$1")"
    [ -n "$home" ] || return 0
    as_account "$1" true || {
        warn "sudo could not run as $1, so this script cannot tell whether their per-user half is enrolled already: this Mac installs its per-user half, as before one row became the default"
        return 0
    }
    # RETIRED-NAME-ANCHOR: the trees the daemon resolves, new first (appdirs.rs
    # OLD_APP): live.roomler.roomler, then live.roomler.roomler-agent, pre-rename.
    for tree in live.roomler.roomler live.roomler.roomler-agent; do
        f="$home/Library/Application Support/$tree/config.toml"
        as_account "$1" test -e "$f" || continue
        if as_account "$1" grep -qE '^[[:space:]]*agent_id[[:space:]]*=[[:space:]]*"[^"]' "$f" 2>/dev/null; then
            return 0
        fi
        as_account "$1" test -r "$f" || return 0
    done
    return 1
}

# postinstall bootstrapped com.roomler.agent into the CONSOLE user's gui
# domain, so kickstart it THERE. `gui/$(id -u)` was wrong under sudo — uid 0
# has no Aqua domain, the error went to /dev/null, and the warning that
# replaced it ("will pick up the config at next login") was misleading. The
# user half (`--user-steps`) runs as the console user, so there the two agree.
kickstart_user_agent() {
    say "restarting the LaunchAgent so it picks up the enrollment"
    launchctl kickstart -k "gui/$1/com.roomler.agent" 2>/dev/null \
        || warn "launchctl kickstart failed — roomlerd will pick up the config at next login"
}

# FR-129 B0 — `--user-steps` on macOS.
user_steps_macos() {
    [ -x "$MACOS_DAEMON_BIN" ] || { echo "error: $MACOS_DAEMON_BIN is not installed — run the privileged steps first" >&2; exit 1; }
    uid="$(id -u)"
    if [ "$uid" != "$CONSOLE_UID" ]; then
        warn "running as uid $uid, but the console user is '$CONSOLE_USER' (uid $CONSOLE_UID) — the LaunchAgent lives in the console user's gui domain, so kickstarting it as anyone else reaches nothing"
    fi
    kickstart_user_agent "$uid"
    macos_permissions_notice
}

# The root half. A SEPARATE enrollment by construction: the hub keys sessions
# on agent_id, so two processes sharing one identity would fight over the
# control WS — the second connection displaces the first.
install_macos_privileged_half() {
    daemon_bin="$1"

    if [ ! -f /Library/LaunchDaemons/com.roomler.daemon.plist ]; then
        warn "the package did not install the LaunchDaemon — skipping the privileged half"
        return 0
    fi

    if [ -n "$CONFIG_FROM" ]; then
        # FR-129 B0 — the caller enrolled this half in its own process (B1:
        # folded into a config already here, through the daemon).
        place_system_config "$MACOS_DAEMON_CONFIG" "$daemon_bin"
    elif as_root test -f "$MACOS_DAEMON_CONFIG"; then
        say "privileged half already enrolled at $MACOS_DAEMON_CONFIG — leaving it alone"
    else
        # `--overlay` writes overlay_enabled with the rest of the enrolled
        # config. The overlay is the ONLY reason this half exists, and choosing
        # to install a root daemon IS the opt-in, so it would be perverse to
        # leave the operator hunting for a config key afterwards.
        # (`overlay_enabled` stays default-off everywhere else — unchanged.)
        say "enrolling the privileged half as '$NAME-daemon' (second single-use token, overlay on)"
        # The install trace rides the environment (see `install_trace`): a
        # root LaunchDaemon is the `system` scope.
        # shellcheck disable=SC2046
        as_root $(install_trace system) "$daemon_bin" --config "$MACOS_DAEMON_CONFIG" \
            enroll --server "$SERVER" --token "$DAEMON_TOKEN" --name "$NAME-daemon" --overlay </dev/null
    fi

    say "starting the privileged half"
    as_root launchctl kickstart -k system/com.roomler.daemon 2>/dev/null \
        || warn "launchctl kickstart failed for the daemon — it will start at next boot"
}

# Whether the root half's config sets KEY = true, read the way the package's
# postinstall guard reads it.
root_config_says() {
    as_root grep -qE "^[[:space:]]*$1[[:space:]]*=[[:space:]]*true" "$MACOS_DAEMON_CONFIG"
}

# FR-43 P3d — `--one-row`: one token, one device row, and since the operator's
# flip (2026-11-19) the default for a Mac that is not enrolled yet
# (macos_default_layout). The root half alone holds
# the enrollment and runs the overlay, and it serves the person's screen through
# a worker it starts in their login session, which holds no enrollment
# (`macos_one_row`). The order is what makes it one command:
#   1. the package, run as a per-user install runs it, so the LaunchAgent comes
#      up as it always has;
#   2. the marker, and the root half enrolled with the overlay on and both
#      switches (`enroll --one-row`);
#   3. the package again. Its postinstall's guard (P2d) reads the switch from
#      the root half's config, removes the LaunchAgent and its plist, and starts
#      the root half, which then owns the worker.
# The guard decides here as it does at every update after, so the installer and
# the daemon cannot disagree about who owns the worker. The marker waits for
# step 2: a release without `enroll --one-row` then stops the install with no
# root half requested and the token unspent.
install_macos_one_row() {
    pkg="$1"; daemon_bin="$2"
    # A Mac whose root half is enrolled already. One row: this run only updates
    # the package. A row of its own: making it one row is the migration's (P3c),
    # which says its plan, keeps a copy of each file it changes and can put the
    # Mac back. Enrolling over it here would leave both rows.
    one_row_already=0
    # The default read the root half already (macos_default_layout).
    [ -n "$ROOT_LAYOUT" ] || ROOT_LAYOUT="$(macos_root_layout)"
    if [ "$ROOT_LAYOUT" = one-row ]; then
        one_row_already=1
    elif [ "$ROOT_LAYOUT" = own-row ]; then
        echo "error: this Mac's root half is enrolled already ($MACOS_DAEMON_CONFIG), as a row of its own. --one-row installs a Mac that is not enrolled yet; to make this one one row, run: sudo roomlerd one-row (it says its plan and asks first, and --revert puts the Mac back). Nothing was changed, and the token is not spent." >&2
        exit 1
    elif [ -z "$TOKEN" ] && [ "$PAIR" != 1 ]; then
        echo "error: --one-row enrolls this Mac's root half as its one row: pass --token <enrollment-jwt> or --pair" >&2
        exit 1
    fi

    if [ "$one_row_already" = 1 ]; then
        say "this Mac is one row already: the package updates, and its enrollment stays${TOKEN:+ (the token is not used)}"
        # The marker is part of the one row: without it the package would
        # remove the root half and put the LaunchAgent back.
        as_root mkdir -p "$(dirname "$MACOS_DAEMON_MARKER")"
        as_root touch "$MACOS_DAEMON_MARKER"
    fi
    say "installing roomlerd (.pkg — sudo required)"
    as_root installer -pkg "$pkg" -target /
    [ -x "$daemon_bin" ] || {
        echo "error: the package did not install $daemon_bin" >&2
        exit 1
    }
    if [ "$one_row_already" = 1 ]; then
        macos_permissions_notice
        return 0
    fi

    # A release from before P3d refuses the flag. Asked before the marker and
    # before the token is spent, so the Mac keeps only the package. Taken by
    # default, the install goes on as the per-user half, which needs nothing
    # the package did not just give it; asked for, it stops.
    if ! "$daemon_bin" enroll --help </dev/null 2>/dev/null | grep -q -- '--one-row'; then
        if [ "$ONE_ROW_BY_DEFAULT" = 1 ]; then
            warn "this release's roomlerd has no 'enroll --one-row' yet, so this Mac installs its per-user half, as before one row became the default"
            ONE_ROW=0
            macos_after_package "$daemon_bin"
            return 0
        fi
        echo "error: this release's roomlerd has no 'enroll --one-row' yet. Nothing was enrolled, the token is not spent, and the package is installed. Run this again without --one-row for two rows (add --daemon-token <second-token> for the root half), or with it once a release carries it." >&2
        exit 1
    fi

    say "requesting the root half (root LaunchDaemon: it holds this Mac's one row and runs the overlay)"
    as_root mkdir -p "$(dirname "$MACOS_DAEMON_MARKER")"
    as_root touch "$MACOS_DAEMON_MARKER"

    if [ "$PAIR" = 1 ]; then
        say "pairing this Mac as '$NAME' with $SERVER, as its one row, overlay on — open the page below and type the code"
        set -- --pair --server "$SERVER" --name "$NAME"
        [ -z "$PAIR_ORG" ] || set -- "$@" --pair-org "$PAIR_ORG"
    else
        say "enrolling this Mac as '$NAME' against $SERVER, as its one row, overlay on (token is single-use, never echoed)"
        set -- --server "$SERVER" --token "$TOKEN" --name "$NAME"
    fi
    # stdin is /dev/null for the reason enroll_daemon gives: under `curl … | sh`
    # it is the rest of this script. The trace's scope is `system`: the row is
    # a root LaunchDaemon's.
    # shellcheck disable=SC2046
    if ! as_root $(install_trace system) "$daemon_bin" --config "$MACOS_DAEMON_CONFIG" \
        enroll "$@" --overlay --one-row </dev/null; then
        echo "error: not enrolled (see above), so this Mac has no row yet. Run this again with a new token, or --pair, and --one-row." >&2
        exit 1
    fi

    say "installing the package again: its guard reads the switch, removes the per-user LaunchAgent and starts the root half"
    if ! as_root installer -pkg "$pkg" -target /; then
        echo "error: the root half is enrolled as this Mac's one row, but the package did not run again, so the per-user LaunchAgent may still hold the screen. Run this again with --one-row and no token: the Mac is one row already, so it only installs the package." >&2
        exit 1
    fi

    # A person's own enrollment from an earlier install: a one-row Mac ignores
    # it, and nothing runs it any more.
    person_config="$(home_of "$CONSOLE_USER")/Library/Application Support/live.roomler.roomler/config.toml"
    if as_root grep -qE '^[[:space:]]*agent_id[[:space:]]*=[[:space:]]*"[^"]' "$person_config" 2>/dev/null; then
        say "NOTE: '$CONSOLE_USER' also has an enrollment of their own here, from an earlier"
        say "      install. A one-row Mac ignores it and nothing runs it any more, so its row"
        say "      stays offline: delete that row in the dashboard (Devices)."
    fi
    macos_permissions_notice
}

# The agent_id a config names, or nothing: its first such line, which is the
# top-level key (an org's tables come after it).
config_agent_id() {
    as_root sed -n 's/^[[:space:]]*agent_id[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1
}

# FR-141 P2 — the one-row form of the privileged half, `--privileged-steps
# --one-row --config-from FILE`, which the setup wizard runs for a Mac that is
# not enrolled yet. The wizard enrolled the root config in its own process (the
# one token, both switches, as `enroll --one-row` writes them), so this places
# it BEFORE the one package run, and the package's guard reads the switch,
# removes the per-user LaunchAgent and starts the root half. Nothing here
# enrolls, folds, kickstarts or touches a home (FR-147), and no user half
# follows. The marker goes first: the guard honours the switch only beside it
# (postinstall's daemon_supervises_gui_worker), and without it the package
# removes the root half and starts the LaunchAgent, which holds no enrollment.
install_macos_one_row_half() {
    pkg="$1"; daemon_bin="$2"
    # A root config here already is this wizard's own from an earlier attempt
    # (a Retry: the same agent_id), or another row's, which is never written
    # over. The wizard reads the Mac's layout before it pairs; this is the belt.
    keep_placed=0
    if as_root test -f "$MACOS_DAEMON_CONFIG"; then
        own="$(config_agent_id "$CONFIG_FROM")"
        if [ -n "$own" ] && [ "$own" = "$(config_agent_id "$MACOS_DAEMON_CONFIG")" ]; then
            keep_placed=1
        elif root_config_says macos_supervise_gui_worker && root_config_says macos_one_row; then
            echo "error: this Mac is one row already ($MACOS_DAEMON_CONFIG), under another enrollment, so this install changes nothing: run Roomler Setup again and it installs nothing over it. Nothing was changed." >&2
            exit 1
        else
            echo "error: this Mac's root half is enrolled already ($MACOS_DAEMON_CONFIG), as a row of its own, so it keeps its layout. To make it one row, run: sudo roomlerd one-row (it says its plan and asks first, and --revert puts the Mac back). Nothing was changed." >&2
            exit 1
        fi
    fi

    say "requesting the root half (root LaunchDaemon: it holds this Mac's one row and runs the overlay)"
    as_root mkdir -p "$(dirname "$MACOS_DAEMON_MARKER")"
    as_root touch "$MACOS_DAEMON_MARKER"
    if [ "$keep_placed" = 1 ]; then
        say "the root config an earlier attempt placed is this one ($MACOS_DAEMON_CONFIG): it stays"
    else
        say "placing the root config the wizard enrolled at $MACOS_DAEMON_CONFIG (root-owned, 0600): this Mac's one row"
        # gid 0 is wheel on a Mac.
        as_root install -m 600 -o root -g 0 "$CONFIG_FROM" "$MACOS_DAEMON_CONFIG"
    fi

    say "installing roomlerd (.pkg — its guard reads the switch, removes the per-user LaunchAgent and starts the root half)"
    # Stdin from /dev/null: in a piped run, stdin is the rest of this script,
    # and bash, macOS's /bin/sh, reads it a line at a time.
    as_root installer -pkg "$pkg" -target / </dev/null
    [ -x "$daemon_bin" ] || {
        echo "error: the package did not install $daemon_bin" >&2
        exit 1
    }
    # The wizard compared the release with the first one-row release before it
    # spent the token. This is the belt, as on the terminal route.
    if ! "$daemon_bin" enroll --help </dev/null 2>/dev/null | grep -q -- '--one-row'; then
        echo "error: this release's roomlerd has no one-row form, so it does not read the root config as one row. Remove $MACOS_DAEMON_CONFIG and $MACOS_DAEMON_MARKER, then run Roomler Setup again once a newer release is out." >&2
        exit 1
    fi
    macos_permissions_notice
}

# macOS grants these two by hand, per binary, and never errors when they are
# missing: capture silently returns wallpaper-only frames and injected input is
# silently dropped. The agent logs both, but to a file under /tmp that nobody
# is told about — so say it here, where the person installing is still looking.
macos_permissions_notice() {
    say ""
    say "ONE MANUAL STEP REMAINS — macOS will not grant these without you:"
    # #3164 — the panes list the agent as `roomlerd`, the bundle's FILE name,
    # and its prompts say "“roomlerd” would like to…" (measured on macOS 15.7),
    # not its CFBundleName `Roomler Daemon`, which this named from FR-46 P5b
    # until #3164. The menu-bar app's own entry, `Roomler`, changes nothing.
    # The restart is the kickstart, on purpose: this script ships with the
    # server, and an agent before #3164 goes OFFLINE on macOS's "Quit & Reopen".
    say "  System Settings → Privacy & Security → Screen & System Audio Recording → turn on 'roomlerd'"
    say "  System Settings → Privacy & Security → Accessibility                   → turn on 'roomlerd'"
    say ""
    say "Without Screen Recording the remote screen is blank; without Accessibility the"
    say "remote keyboard and mouse do nothing. Neither reports an error. The 'Roomler'"
    say "entry is the menu-bar app, not roomlerd. macOS applies Screen Recording only"
    say "after roomlerd restarts:"
    if [ "$ONE_ROW" = 1 ]; then
        # FR-43 P3d — a one-row Mac has no LaunchAgent. The root half starts the
        # worker, and a worker never outlives it, so its restart starts a fresh one.
        say "  sudo launchctl kickstart -k system/com.roomler.daemon"
    else
        say "  launchctl kickstart -k gui/$CONSOLE_UID/com.roomler.agent"
    fi
}

# FR-102 — the install trace: tell the server HOW this install happened, so
# the device row carries `install: {method: script-sh, scope: …}`. Through the
# ENVIRONMENT, never the `--install-method` flag: this script installs whatever
# release is current, and a daemon from before that flag existed refuses an
# argument it does not know — the enrollment would fail on every host until
# the next agent release. An older daemon simply ignores the variables. `env`
# carries the pair across `sudo`, which may strip `VAR=value` words from the
# command line depending on the sudoers policy.
install_trace() {
    echo "env ROOMLER_INSTALL_METHOD=script-sh ROOMLER_INSTALL_SCOPE=$1"
}

enroll_daemon() {
    daemon_bin="$1"
    # --system enrolls as root into the machine-global path the system unit
    # runs with; the per-user flow keeps the caller's own profile.
    if [ "$SYSTEM" = 1 ]; then
        enroll_sudo="sudo"
        enroll_bin="$daemon_bin --config $SYSTEM_CONFIG"
        enroll_trace="$(install_trace system)"
    elif [ "$OS" = Darwin ] && [ "$(id -u)" = 0 ]; then
        # See `as_console_user`: the LaunchAgent runs as the console user and
        # reads that user's config, so the enroll has to write it AS them.
        # Running it as root here is what silently broke the whole install.
        enroll_sudo="sudo -H -u $CONSOLE_USER"
        enroll_bin="$daemon_bin"
        enroll_trace="$(install_trace per-user)"
    else
        enroll_sudo=""
        enroll_bin="$daemon_bin"
        enroll_trace="$(install_trace per-user)"
    fi
    if [ "$NO_ENROLL" = 1 ] || { [ -z "$TOKEN" ] && [ "$PAIR" != 1 ]; }; then
        [ "$NO_ENROLL" = 1 ] || warn "no --token or --pair given — skipping enrollment"
        say "enroll later with: $enroll_sudo $enroll_bin enroll --server $SERVER --token <enrollment-jwt> --name \"$NAME\"   (or --pair in place of --token)"
        return 0
    fi
    if [ "$PAIR" = 1 ]; then
        # FR-129 A4 — the daemon pairs in its own process: it prints the code,
        # polls, asks "Join …?" on /dev/tty and enrolls with the token the
        # approval delivered, which therefore never appears on a command line.
        # A refusal — a no, a --pair-org the approval did not name, no
        # terminal and no --pair-org — exits 1 with nothing enrolled, and the
        # install stops here, as it stops when a pasted token is refused.
        #
        # stdin is /dev/null on purpose. Under `curl … | sh` this script's
        # stdin IS the rest of the script, still being read. Nothing on this
        # path reads stdin today — the daemon asks on /dev/tty, and sudo
        # 1.9.15 passed a piped script through untouched even with log_stdin
        # set (measured, FR-129 A4) — and the redirect keeps it that way for
        # whatever stands between the two tomorrow. The question and sudo's
        # own password prompt both use /dev/tty, so nothing needs stdin.
        say "pairing this machine as '$NAME' with $SERVER — open the page below and type the code"
        set -- enroll --pair --server "$SERVER" --name "$NAME"
        [ -z "$PAIR_ORG" ] || set -- "$@" --pair-org "$PAIR_ORG"
        # shellcheck disable=SC2086
        if ! $enroll_sudo $enroll_trace $enroll_bin "$@" </dev/null; then
            echo "error: not enrolled (see above). Run this again with --pair, or enroll later with: $enroll_sudo $enroll_bin enroll --pair${PAIR_ORG:+ --pair-org $PAIR_ORG} --server $SERVER --name \"$NAME\"" >&2
            exit 1
        fi
        return 0
    fi
    say "enrolling this machine as '$NAME' against $SERVER (token is single-use, never echoed)"
    # Unquoted on purpose: these are word lists we built ourselves (sudo,
    # env + two VAR=value words, binary + --config + path), none of which
    # contain whitespace.
    # shellcheck disable=SC2086
    $enroll_sudo $enroll_trace $enroll_bin enroll --server "$SERVER" --token "$TOKEN" --name "$NAME" </dev/null
}

# ─── tunnel role ────────────────────────────────────────────────────────────

install_tunnel_linux() {
    # FR-97 P7b — the build for this host's arch. The x86_64 names are the
    # proxy's first ones (`linux-x86_64`, `linux-deb`), kept as they were.
    # Before P7b every host got the x86_64 build: on aarch64, dpkg refused the
    # package for its architecture and the tarball's binary could not run.
    case "$(uname -m)" in
        x86_64|amd64)   tunnel_tar=linux-x86_64;  tunnel_deb=linux-deb ;;
        aarch64|arm64)  tunnel_tar=linux-aarch64; tunnel_deb=linux-deb-aarch64 ;;
        *) echo "error: unsupported Linux architecture $(uname -m)" >&2; exit 1 ;;
    esac
    # aarch64 builds start with the first tunnel release that has them; before
    # it the proxy answers 404, which on its own says nothing.
    if [ "$tunnel_tar" = linux-aarch64 ] &&
        ! curl -fs -o /dev/null "$SERVER/api/tunnel/installer/linux-aarch64/health?version=latest"; then
        echo "error: $SERVER serves no aarch64 build of the roomler CLI yet (its latest tunnel release has none)" >&2
        exit 1
    fi
    if command -v dpkg >/dev/null 2>&1; then
        deb="$STAGE/roomler-cli.deb"
        say "downloading the roomler CLI (.deb, $tunnel_deb) via the proxy"
        download "$SERVER/api/tunnel/installer/$tunnel_deb?version=latest" "$deb"
        if [ "$DOWNLOAD_ONLY" = 1 ]; then
            say "download-only: would run: sudo dpkg -i $deb (the tarball instead, if its dependencies cannot be met here)"
            return 0
        fi
        sudo dpkg --force-confold -i "$deb" </dev/null || sudo apt-get -f install -y -o Dpkg::Options::=--force-confold </dev/null
        # #2472 — a .deb whose dependencies this distro cannot meet is REMOVED
        # again by `apt-get -f`, and nothing is installed: tunnel-v0.3.0-rc.266
        # wants libssl3t64, which Debian 12 and Ubuntu 22.04 call libssl3. The
        # tarball needs only libssl.so.3, which both ship.
        if ! tunnel_cli_runs; then
            warn "the .deb did not install here (its dependencies cannot be met on this distro) — installing the tarball instead"
            tarball="$STAGE/roomler-cli.tar.gz"
            download "$SERVER/api/tunnel/installer/$tunnel_tar?version=latest" "$tarball"
            install_tunnel_tarball "$tarball"
        fi
    else
        tarball="$STAGE/roomler-cli.tar.gz"
        say "downloading the roomler CLI (tarball, $tunnel_tar) via the proxy"
        download "$SERVER/api/tunnel/installer/$tunnel_tar?version=latest" "$tarball"
        if [ "$DOWNLOAD_ONLY" = 1 ]; then
            say "download-only: would extract to /usr/local/bin"
            return 0
        fi
        install_tunnel_tarball "$tarball"
    fi
    require_tunnel_cli
    enroll_tunnel
}

install_tunnel_macos() {
    tarball="$STAGE/roomler-cli.tar.gz"
    say "downloading the roomler CLI (universal tarball) via the proxy"
    download "$SERVER/api/tunnel/installer/macos?version=latest" "$tarball"
    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        say "download-only: would extract to /usr/local/bin"
        return 0
    fi
    install_tunnel_tarball "$tarball"
    require_tunnel_cli
    enroll_tunnel
}

# Does the installed CLI run here? `command -v` alone is not enough: a binary
# for another architecture, or one missing a library, is on PATH too.
tunnel_cli_runs() {
    cli="$(command -v roomler || true)"
    [ -n "$cli" ] && "$cli" --version </dev/null >/dev/null 2>&1
}

# #2472 — never say "done" with nothing installed.
require_tunnel_cli() {
    if ! tunnel_cli_runs; then
        echo "error: the roomler CLI did not install: no working \`roomler\` on PATH" >&2
        exit 1
    fi
    say "installed: $(printable_version "$(roomler --version </dev/null 2>/dev/null | head -n 1)" 'roomler ')"
}

install_tunnel_tarball() {
    tarball="$1"
    xdir="$STAGE/tunnel"
    mkdir -p "$xdir"
    tar -xzf "$tarball" -C "$xdir"
    # Archives ship BOTH names since the P3d rename; prefer `roomler`.
    bin=""
# RETIRED-NAME-ANCHOR-BEGIN
# The tunnel CLI is installed on hosts that predate the rename, so the archive
# may carry either name and an existing `roomler-tunnel` on PATH must keep
# working. The symlink below is that compatibility promise, not a leftover.
    for name in roomler roomler-tunnel; do
        found="$(find "$xdir" -maxdepth 2 -type f -name "$name" | head -n 1)"
        [ -n "$found" ] && { bin="$found"; break; }
    done
    [ -n "$bin" ] || { echo "error: no roomler/roomler-tunnel binary in the archive" >&2; exit 1; }
    say "installing $(basename "$bin") to /usr/local/bin/roomler (sudo required)"
    sudo install -m 755 "$bin" /usr/local/bin/roomler
    # Legacy-name convenience symlink, matching the archives' compat alias.
    sudo ln -sf /usr/local/bin/roomler /usr/local/bin/roomler-tunnel
}

enroll_tunnel() {
    cli="$(command -v roomler || command -v roomler-tunnel || true)"
# RETIRED-NAME-ANCHOR-END
    [ -n "$cli" ] || cli=/usr/local/bin/roomler
    if [ "$NO_ENROLL" = 1 ] || [ -z "$TOKEN" ]; then
        [ "$NO_ENROLL" = 1 ] || warn "no --token given — skipping enrollment"
        say "enroll later with: $cli enroll --server $SERVER --token <tunnel-enrollment-jwt> --name \"$NAME\""
        return 0
    fi
    say "enrolling this tunnel client as '$NAME' against $SERVER (token is single-use, never echoed)"
    "$cli" enroll --server "$SERVER" --token "$TOKEN" --name "$NAME" </dev/null
}

# FR-93 P6d — the tool that installs a local .rpm and resolves its
# dependencies from the distro's repositories; nothing when there is none.
desktop_rpm_tool() {
    for t in dnf zypper yum; do
        if command -v "$t" >/dev/null 2>&1; then
            echo "$t"
            return 0
        fi
    done
    return 1
}

# Install a downloaded companion package with this host's package manager.
desktop_install() {
    case "$1" in
        *.deb)
            # apt pulls webkit2gtk / GTK / appindicator when dpkg reports them
            # missing, which on a fresh desktop it usually will, and without
            # their Recommends, which run to ImageMagick and speech recognition.
            # A companion that cannot finish comes off again: half-configured,
            # it blocks apt for the whole host, the daemon's next update included.
            deb_install "$1" --no-install-recommends || {
                as_root dpkg --remove roomler-desktop || true
                return 1
            }
            ;;
        *.rpm)
            # The package is ours and its sha256 is checked by the caller;
            # zypper alone refuses an unsigned local package without being told.
            case "$(desktop_rpm_tool)" in
                dnf) as_root dnf install -y "$1" ;;
                zypper) as_root zypper --non-interactive install --allow-unsigned-rpm "$1" ;;
                yum) as_root yum install -y "$1" ;;
                *) return 1 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

# FR-27 — the Linux desktop companion, from its OWN package: a .deb, or an
# .rpm on the hosts with no dpkg (FR-93 P6d).
#
# A SEPARATE package on purpose: the daemon .deb installs on headless nodes
# across the fleet, and folding webkit2gtk + GTK into it to ship a menu-bar app
# they cannot display would be a real regression for them.
#
# Installed by default when this box has a graphical session, because the
# companion IS the consent prompt surface — a device set to "Prompt on host"
# without one cannot ask anybody, and the operator only finds out when a
# session times out for no stated reason.
#
# Never fatal. A daemon with no companion is still a working daemon; it just
# has no on-screen way to answer a prompt, which this says out loud.
#
# Reads `arch` and `releases` from install_daemon_linux, which always runs
# first (the case dispatch below calls them in that order).
install_desktop_linux() {
    if [ "$DESKTOP" = 0 ]; then
        say "skipping the desktop companion (--no-desktop)"
        return 0
    fi
    if [ -z "$DESKTOP" ]; then
        # Probe, don't ask. A display or a login session is the honest signal
        # that someone could SEE a prompt on this box.
        if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ] &&
            ! { command -v loginctl >/dev/null 2>&1 &&
                loginctl list-sessions --no-legend 2>/dev/null | grep -q .; }; then
            say "no graphical session detected — skipping the desktop companion (--desktop forces it)"
            return 0
        fi
    fi
    # FR-93 P6d — a dpkg host takes the .deb; an RPM host (Fedora, the RHEL
    # family, openSUSE) the .rpm. Either way the host's own package manager
    # pulls webkit2gtk, GTK and the tray library from the distro's repositories.
    if command -v dpkg >/dev/null 2>&1; then
        desktop_ext=deb
    elif command -v rpm >/dev/null 2>&1 && desktop_rpm_tool >/dev/null; then
        desktop_ext=rpm
    else
        say "no dpkg and no dnf/zypper/yum here — the desktop companion ships as a .deb and an .rpm; skipping"
        return 0
    fi

    desktop_pattern="roomler-desktop-.*${arch}-unknown-linux-gnu\\.${desktop_ext}"
    desktop_url="$(asset_field_for "$releases" "$desktop_pattern" browser_download_url)"
    if [ -z "$desktop_url" ]; then
        say "no roomler-desktop .${desktop_ext} for ${arch} in this release — skipping the companion"
        return 0
    fi
    desktop_digest="$(asset_field_for "$releases" "$desktop_pattern" digest)"
    # FR-129 B0 — never fatal still holds in a privileged half, but so does
    # "root places nothing it cannot verify": an undigested companion is
    # skipped there, where the daemon package in the same state is an error.
    if [ -z "$desktop_digest" ] && [ "$DIGEST_REQUIRED" = 1 ]; then
        warn "no sha256 digest published for the companion .${desktop_ext} — an elevated install places nothing it cannot verify; skipping the companion (the daemon is unaffected)"
        return 0
    fi
    desktop_pkg="$STAGE/roomler-desktop.${desktop_ext}"
    download "$desktop_url" "$desktop_pkg"
    verify_sha256 "$desktop_pkg" "$desktop_digest"

    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        if [ "$desktop_ext" = deb ]; then
            say "download-only: would run: sudo dpkg -i $desktop_pkg"
        else
            say "download-only: would run: sudo $(desktop_rpm_tool) install $desktop_pkg"
        fi
        return 0
    fi
    say "installing the roomler-desktop companion (.${desktop_ext} — sudo required)"
    if desktop_install "$desktop_pkg"; then
        # FR-84 D6 — the daemon (started above) watches for the companion and
        # opens it once, with the Welcome tour, in the logged-in graphical
        # session; the package's XDG entry starts it at every later login.
        say "desktop companion installed — the Roomler service opens it on this screen within a few"
        say "  seconds (the Welcome tour), or at the next login if nobody is signed in graphically."
    else
        warn "the desktop companion did not install; the daemon is unaffected."
        warn "  Without it this device has no on-screen consent prompt — use"
        warn "  'roomler consent --list' / '--approve', or set it to email/push consent."
    fi
}

# ─── uninstall (FR-97 P6d) ──────────────────────────────────────────────────
#
# `--uninstall` removes what any install path put on this machine: this
# script, the .deb, the tarball, the companion's .rpm, the .pkg, the tunnel
# CLI. Every step acts only on what is there, so it works on a partial
# install, on one made by hand, and when run twice. The Windows twin is
# `install.ps1 -Uninstall`.
#
# The ORDER is the design:
#   1. Every service stops THROUGH ITS MANAGER while its files are still on
#      disk. The stop is a SIGTERM, the daemon's clean stop: it takes back the
#      exit routes and the DNS steer it put in the host (FR-97 P0e), and an
#      ephemeral device unenrolls itself. Delete the files first and nothing
#      that would heal the host at its next boot is left installed. A daemon
#      no manager owns (started by hand, or an orphan) gets the same SIGTERM;
#      one that ignores it is reported, never SIGKILLed, which would skip the
#      very cleanup this order exists for. (The companion, a UI with nothing
#      to clean up, is killed if it outlives its SIGTERM.)
#   2. The packages, then what a tarball put down (only files no package
#      owns), then the login registrations of EVERY account: a LaunchAgent
#      left behind is respawned against a missing binary at every login.
#   3. Unless --keep-config, the config. It holds the device's credential,
#      and an uninstall that leaves a live token on disk is not one. Only the
#      trees of the account running this (the one behind sudo; on a Mac also
#      the console user) and root's; another account's are listed, not removed.
#   4. "done" only if every step held. Otherwise each failure is named, and
#      the exit status is 1.
#
# It cannot revoke the device. A permanent device may not remove itself from
# the server (only an ephemeral one may, in step 1), so the last line says how.

UNINSTALL_FAILED=""

# Recorded, never fatal: one part that will not go must not keep the rest on
# disk. The summary names every one.
uninstall_failed() {
    warn "$*"
    UNINSTALL_FAILED="$UNINSTALL_FAILED
  - $*"
}

# Root for one command: directly when this already is root (a container has
# no sudo), else through sudo.
as_root() {
    if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi
}

# Install a local .deb and what it depends on. `dpkg -i` alone is enough where
# the dependencies are already here, and it needs no mirror.
#
# ⚠️ Never `apt-get -f install` with no package named. When it cannot reach a
# dependency it "fixes" the host by REMOVING the package and exits 0. A fresh
# image has no package lists, so that removed the daemon it had just been handed,
# and over a working install it deleted a running daemon (#3204). Naming the
# package keeps it in the solution, so apt refuses instead and what dpkg unpacked
# stays. --fix-broken has to stay too: without it apt will not touch a package
# dpkg left half-configured, and stops before it looks for a dependency.
# $2, optional, is one more apt-get option. An edited conffile is kept (#3926).
deb_install() {
    as_root dpkg --force-confold -i "$1" </dev/null && return 0
    as_root apt-get update -qq ||
        warn "apt-get update failed: resolving the dependencies from the package lists this host already has"
    as_root apt-get install -y --fix-broken -o DPkg::Lock::Timeout=60 -o Dpkg::Options::=--force-confold ${2:-} "$1" </dev/null
}

# Relay a privileged helper's report: every line said, every FAILED line
# recorded as a failure.
relay() {
    while IFS= read -r line; do
        case "$line" in
            '') ;;
            FAILED\ *) uninstall_failed "could not ${line#FAILED }" ;;
            *) say "$line" ;;
        esac
    done <<EOF
$1
EOF
}

# Run a small script as root, ONE privileged call for a whole list (a home
# this account cannot read is then no obstacle), and relay its report.
root_helper() {
    script="$1"; shift
    rc=0
    out="$(as_root sh -c "$script" sh "$@" 2>&1)" || rc=$?
    relay "$out"
    [ "$rc" = 0 ] || uninstall_failed "run a privileged step (exit $rc)"
}

# Remove each path given that exists: a file, a link or a whole directory.
# Every caller passes a fixed Roomler name, absolute or under a home.
remove_paths() {
    [ $# -gt 0 ] || return 0
    # shellcheck disable=SC2016 # the script expands as root, not here
    root_helper 'for p do
        if [ -L "$p" ] || [ -e "$p" ]; then
            if rm -rf -- "$p"; then echo "removed $p"; else echo "FAILED remove $p"; fi
        fi
    done' "$@"
}

# Every local account as "name home", root included. A macOS service account
# (`_name`) never holds an install.
local_accounts() {
    if [ "$OS" = Darwin ]; then
        dscl . -list /Users NFSHomeDirectory 2>/dev/null |
            awk 'NF == 2 && $1 !~ /^_/ { print $1, $2 }'
    else
        awk -F: '$6 ~ /^\/./ { print $1, $6 }' /etc/passwd 2>/dev/null
    fi
}

home_of() {
    if [ "$OS" = Darwin ]; then
        dscl . -read "/Users/$1" NFSHomeDirectory 2>/dev/null | awk '{ print $2; exit }'
    else
        getent passwd "$1" 2>/dev/null | cut -d: -f6
    fi
}

# The accounts whose own install this removes, config included: the caller,
# or the account behind sudo; on a Mac also the console user, who runs the
# per-user half. Root's trees go with the system's.
uninstall_accounts() {
    {
        if [ "$(id -u)" != 0 ]; then
            id -un
        elif [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
            echo "$SUDO_USER"
        fi
        if [ "$OS" = Darwin ]; then
            c="$(stat -f %Su /dev/console 2>/dev/null || true)"
            if [ -n "$c" ] && [ "$c" != root ]; then echo "$c"; fi
        fi
    } | awk '!seen[$0]++'
}

# One account's config and state trees: the daemon's (its companion's state
# lives in it too), the portal's restore token, the tunnel CLI's.
account_config_paths() {
    h="$1"
    case "$h" in ''|/) return 0 ;; esac
    if [ "$OS" = Darwin ]; then
        echo "$h/Library/Application Support/live.roomler.roomler"
        # RETIRED-NAME-ANCHOR(2): the tunnel CLI's config segment is still the
        # old name (roomler-cli config.rs), and a pre-rename daemon tree may
        # still hold an enrolled credential: skipping either leaves a live token.
        echo "$h/Library/Application Support/ai.roomler.roomler-tunnel"
        echo "$h/Library/Application Support/live.roomler.roomler-agent"
    else
        echo "$h/.config/roomler"
        echo "$h/.local/share/roomler"
        echo "$h/.local/state/roomler"
        # RETIRED-NAME-ANCHOR(3): as above — the tunnel CLI's current config
        # segment, then the two pre-rename daemon trees.
        echo "$h/.config/roomler-tunnel"
        echo "$h/.config/roomler-agent"
        echo "$h/.local/share/roomler-agent"
    fi
}

# Run `remove_paths` over newline-separated paths (a macOS path has a space).
remove_listed() {
    listed="$1"
    set --
    while IFS= read -r p; do
        if [ -n "$p" ]; then set -- "$@" "$p"; fi
    done <<EOF
$listed
EOF
    remove_paths "$@"
}

# The pids of every process with exactly this name. A minimal container has
# no procps, so read /proc there.
find_procs() {
    if command -v pgrep >/dev/null 2>&1; then
        pgrep -x "$1" 2>/dev/null || true
    elif [ -d /proc ]; then
        for d in /proc/[0-9]*; do
            if [ "$(cat "$d/comm" 2>/dev/null || true)" = "$1" ]; then echo "${d#/proc/}"; fi
        done
    fi
}

describe_proc() {
    if command -v ps >/dev/null 2>&1; then
        ps -o user=,command= -p "$1" 2>/dev/null || true
    else
        tr '\0' ' ' < "/proc/$1/cmdline" 2>/dev/null || true
    fi
}

# Wait up to $2 seconds for every process named $1 to be gone.
procs_gone_within() {
    n=0
    while [ -n "$(find_procs "$1")" ]; do
        n=$((n + 1))
        [ "$n" -ge "$2" ] && return 1
        sleep 1
    done
    return 0
}

# Step 1's sweep: what still runs once every manager has stopped its own.
# $2 is the grace a manager's own stop gets first: `launchctl bootout` returns
# while the job is still draining, where systemd's stop has already waited.
# Then the same SIGTERM. The daemon is never SIGKILLed: that would skip its
# cleanup, so a survivor is reported. The companion is a UI with nothing to
# clean up, so a straggler is killed, as the .pkg postinstall does.
stop_leftovers() {
    name="$1"; grace="$2"
    procs_gone_within "$name" "$grace" && return 0
    for pid in $(find_procs "$name"); do
        say "stopping $name pid $pid, which no service manager stopped: $(describe_proc "$pid")"
        as_root kill -TERM "$pid" 2>/dev/null || true
    done
    procs_gone_within "$name" 30 && return 0
    for pid in $(find_procs "$name"); do
        if [ "$name" = roomler-desktop ]; then
            warn "$name pid $pid outlived its SIGTERM by 30 s; killing it (a UI, nothing to clean up)"
            as_root kill -KILL "$pid" 2>/dev/null || true
        else
            uninstall_failed "stop $name pid $pid within 30 s of a SIGTERM: $(describe_proc "$pid")"
        fi
    done
    if [ "$name" = roomler-desktop ] && ! procs_gone_within "$name" 5; then
        uninstall_failed "stop $name: it outlived a SIGKILL"
    fi
}

# Step 3's honesty: the config another account still holds, listed.
report_other_config() {
    targets=" $(printf '%s\n' "$1" | tr '\n' ' ') "
    list=""
    while read -r name home; do
        [ "$name" = root ] && continue
        case "$targets" in *" $name "*) continue ;; esac
        list="$list
$(account_config_paths "$home")"
    done <<EOF
$(local_accounts)
EOF
    set --
    while IFS= read -r p; do
        if [ -n "$p" ]; then set -- "$@" "$p"; fi
    done <<EOF
$list
EOF
    [ $# -gt 0 ] || return 0
    # shellcheck disable=SC2016 # the script expands as root, not here
    left="$(as_root sh -c 'for p do if [ -e "$p" ]; then echo "  $p"; fi; done' sh "$@" 2>/dev/null || true)"
    if [ -n "$left" ]; then
        say "NOTE: other accounts' Roomler config is left in place (each holds that account's own device credential):"
        printf '%s\n' "$left"
        say "      Remove it as that account, or as root."
    fi
}

# ── Linux ──

# The per-user unit is in the account's own systemd, reachable on that
# account's bus: directly when this IS that account, else as root on
# /run/user/<uid>/bus, which exists while its manager runs.
user_systemctl() {
    u="$1"; shift
    uid="$(id -u "$u" 2>/dev/null)" || return 1
    if [ "$(id -u)" = "$uid" ]; then
        systemctl --user "$@"
    elif [ "$(id -u)" = 0 ] && [ -S "/run/user/$uid/bus" ]; then
        runuser -u "$u" -- env XDG_RUNTIME_DIR="/run/user/$uid" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" systemctl --user "$@"
    else
        return 1
    fi
}

# Stop (and disable) one unit if this host has it. An absent unit, and a
# masked or disabled one that is not running, are left alone. "Running"
# includes `activating`: a unit waiting out its RestartSec starts again
# unless it is stopped.
stop_unit() {
    who="$1"; unit="$2"
    if [ "$who" = system ]; then
        st="$(systemctl is-enabled "$unit" 2>/dev/null || true)"
        state="$(systemctl show -p ActiveState --value "$unit" 2>/dev/null || true)"
    else
        st="$(user_systemctl "$who" is-enabled "$unit" 2>/dev/null || true)"
        state="$(user_systemctl "$who" show -p ActiveState --value "$unit" 2>/dev/null || true)"
    fi
    case "$st" in
        enabled*|linked*|alias|indirect) verb="disable --now" ;;
        *)
            case "$state" in
                active|activating|deactivating|reloading) verb=stop ;;
                *) return 0 ;;
            esac
            ;;
    esac
    label="$unit"; [ "$who" = system ] || label="$who's $unit"
    say "stopping $label"
    if [ "$who" = system ]; then
        # shellcheck disable=SC2086
        as_root systemctl $verb "$unit" >/dev/null 2>&1 || uninstall_failed "stop $label"
    else
        # shellcheck disable=SC2086
        user_systemctl "$who" $verb "$unit" >/dev/null 2>&1 || uninstall_failed "stop $label"
    fi
}

# Every account with a running user manager, as names. Root reaches each one;
# any other caller only its own.
accounts_with_a_user_manager() {
    if [ "$(id -u)" = 0 ]; then
        for d in /run/user/[0-9]*; do
            [ -S "$d/bus" ] || continue
            getent passwd "${d#/run/user/}" 2>/dev/null | cut -d: -f1
        done
    else
        id -un
    fi
}

uninstall_stop_linux() {
    if ! command -v systemctl >/dev/null 2>&1 || [ ! -d /run/systemd/system ]; then
        say "no systemd running here: no service to stop through it"
        return 0
    fi
    # The update half first, so nothing begins an install under us; then let
    # a helper run already in flight finish, because killing it mid-install
    # would leave dpkg holding a half-installed package for step 2.
    stop_unit system roomler-update.timer
    stop_unit system roomler-update.path
    n=0
    while [ "$(systemctl show -p SubState --value roomler-update.service 2>/dev/null || true)" = start ]; do
        [ "$n" = 0 ] && say "waiting for roomler-update.service to finish: it is installing an update"
        n=$((n + 1))
        [ "$n" -ge 300 ] && { warn "roomler-update.service still runs after 300 s; stopping it"; break; }
        sleep 1
    done
    stop_unit system roomler-update.service
    stop_unit system roomlerd.service
    for acct in $(accounts_with_a_user_manager); do
        stop_unit "$acct" roomler.service
    done
}

remove_packages_linux() {
    if command -v dpkg-query >/dev/null 2>&1; then
        pkgs=""
        # Dependents first: the companion depends on the daemon. Then the
        # tunnel CLI.
        # RETIRED-NAME-ANCHOR: the last two are the packages the daemon's .deb
        # took over (Cargo.toml `replaces`); a host that had them keeps their
        # dpkg entries until they are removed by name.
        for p in roomler-desktop roomlerd roomler-cli roomler-tunnel roomler-agent; do
            # The status letter: i installed, c only its config left, n none.
            case "$(dpkg-query -W -f='${db:Status-Abbrev}' "$p" 2>/dev/null | cut -c2 || true)" in
                ''|n) ;;
                c) [ "$KEEP_CONFIG" = 1 ] || pkgs="$pkgs $p" ;;
                *) pkgs="$pkgs $p" ;;
            esac
        done
        if [ -n "$pkgs" ]; then
            mode=--purge
            [ "$KEEP_CONFIG" = 1 ] && mode=--remove
            say "removing the packages:$pkgs (dpkg $mode)"
            # shellcheck disable=SC2086
            as_root dpkg "$mode" $pkgs || uninstall_failed "remove the packages:$pkgs (dpkg $mode)"
        fi
    fi
    if command -v rpm >/dev/null 2>&1 && rpm -q roomler-desktop >/dev/null 2>&1; then
        say "removing the roomler-desktop package (rpm)"
        as_root rpm -e roomler-desktop || uninstall_failed "remove the roomler-desktop package (rpm -e)"
    fi
}

# What a tarball put down (scripts/stage-linux-tarball.sh, and the tunnel
# CLI's /usr/local/bin), where no package owns it: a path a package still owns
# is that package's to remove.
remove_tarball_linux() {
    set --
    # RETIRED-NAME-ANCHOR(5): the tarball's lib dir is the binary's RPATH and
    # its doc dir the payload's (as in repair_tarball_owners); roomler-tunnel
    # is the CLI's legacy-name symlink, which install_tunnel_tarball creates.
    for f in /usr/bin/roomlerd /usr/bin/roomler /usr/lib/roomler-agent \
             /usr/lib/systemd/system/roomlerd.service /usr/lib/systemd/user/roomler.service \
             /usr/lib/systemd/system/roomler-update.service /usr/lib/systemd/system/roomler-update.timer \
             /usr/lib/systemd/system/roomler-update.path /usr/share/doc/roomler-agent \
             /usr/local/bin/roomler /usr/local/bin/roomler-tunnel; do
        { [ -L "$f" ] || [ -e "$f" ]; } || continue
        owner=""
        if command -v dpkg >/dev/null 2>&1; then
            owner="$(dpkg -S "$f" 2>/dev/null | head -n 1 | cut -d: -f1 || true)"
        fi
        if [ -z "$owner" ] && command -v rpm >/dev/null 2>&1 && rpm -qf "$f" >/dev/null 2>&1; then
            owner="$(rpm -qf "$f" 2>/dev/null | head -n 1 || true)"
        fi
        if [ -n "$owner" ]; then
            warn "leaving $f: the package $owner owns it"
            continue
        fi
        set -- "$@" "$f"
    done
    remove_paths "$@"
}

# Login registrations, for every account: they name a program that is gone.
# The per-user unit's enable links (its WantedBy), and the companion's own
# autostart entry, only where it is ours (`X-Roomler-Managed`).
remove_registrations_linux() {
    links=""
    entries=""
    while read -r name home; do
        case "$home" in ''|/) continue ;; esac
        links="$links
$home/.config/systemd/user/default.target.wants/roomler.service
$home/.config/systemd/user/graphical-session.target.wants/roomler.service"
        entries="$entries
$home/.config/autostart/roomler-desktop.desktop"
    done <<EOF
$(local_accounts)
EOF
    remove_listed "$links"
    set --
    while IFS= read -r p; do
        if [ -n "$p" ]; then set -- "$@" "$p"; fi
    done <<EOF
$entries
EOF
    # shellcheck disable=SC2016 # the script expands as root, not here
    root_helper 'for p do
        if grep -qs "X-Roomler-Managed=true" "$p"; then
            if rm -f -- "$p"; then echo "removed $p"; else echo "FAILED remove $p"; fi
        fi
    done' "$@"
    if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
        as_root systemctl daemon-reload >/dev/null 2>&1 || true
        for acct in $(accounts_with_a_user_manager); do
            user_systemctl "$acct" daemon-reload >/dev/null 2>&1 || true
        done
    fi
}

uninstall_linux() {
    uninstall_stop_linux
    # No grace: every stop above has already waited for its unit.
    stop_leftovers roomlerd 0
    stop_leftovers roomler-desktop 0
    remove_packages_linux
    remove_tarball_linux
    remove_registrations_linux
    # The wake file the update helper watches (FR-96): runtime, never config.
    remove_paths /var/tmp/roomler-update-check
    if [ "$KEEP_CONFIG" = 1 ]; then
        say "keeping the config (--keep-config)"
        return 0
    fi
    accounts="$(uninstall_accounts)"
    list="$(for a in $accounts root; do account_config_paths "$(home_of "$a")"; done)"
    # The system config (/etc/roomler holds a system install's credential),
    # the system unit's environment file and an administrator's drop-ins.
    # RETIRED-NAME-ANCHOR: the pre-rename system config dir; a host that never
    # migrated holds its enrolled credential there.
    remove_paths /etc/roomler /etc/roomler-agent /etc/default/roomlerd \
        /etc/systemd/system/roomlerd.service.d
    remove_listed "$list"
    report_other_config "$accounts"
}

# ── macOS ──

# Whether com.roomler.update is installing now: the process launchd runs for it
# has an `installer` child. launchctl's whole answer is read before it is
# matched, as the .pkg postinstall reads it (#3783).
update_helper_installs() {
    out="$(as_root launchctl print system/com.roomler.update 2>/dev/null)" || return 1
    pid="$(printf '%s\n' "$out" | awk '$1 == "pid" && $2 == "=" { print $3; exit }')"
    [ -n "$pid" ] && pgrep -P "$pid" -x installer >/dev/null 2>&1
}

uninstall_stop_macos() {
    # The update helper first, and never in the middle of an install: booting
    # it out kills its whole process group, `installer` included (the .pkg
    # postinstall's own warning). Only a helper running `installer` is waited
    # for. One without it is checking, downloading, or waiting for live work
    # to end (FR-151), which can take hours: it is stopped at once, and it
    # exits on that SIGTERM without installing.
    if as_root launchctl print system/com.roomler.update >/dev/null 2>&1; then
        n=0
        while update_helper_installs; do
            [ "$n" = 0 ] && say "waiting for com.roomler.update to finish: it is installing an update"
            n=$((n + 1))
            [ "$n" -ge 300 ] && { warn "com.roomler.update still installs after 300 s; stopping it"; break; }
            sleep 1
        done
        say "stopping com.roomler.update"
        as_root launchctl bootout system/com.roomler.update 2>/dev/null ||
            uninstall_failed "stop com.roomler.update"
    fi
    # Every account's per-user half and companion: one per GUI login.
    uids="$(dscl . -list /Users UniqueID 2>/dev/null | awk '$1 !~ /^_/ && $2 >= 500 { print $2 }' || true)"
    # shellcheck disable=SC2016,SC2086 # the script expands as root; one uid per word
    root_helper 'for uid do
        for l in com.roomler.desktop com.roomler.agent; do
            if launchctl print "gui/$uid/$l" >/dev/null 2>&1; then
                if launchctl bootout "gui/$uid/$l" 2>/dev/null; then
                    echo "stopping gui/$uid/$l"
                else
                    echo "FAILED stop gui/$uid/$l"
                fi
            fi
        done
    done' $uids
    if as_root launchctl print system/com.roomler.daemon >/dev/null 2>&1; then
        say "stopping com.roomler.daemon (the root half)"
        as_root launchctl bootout system/com.roomler.daemon 2>/dev/null ||
            uninstall_failed "stop com.roomler.daemon"
    fi
}

uninstall_macos() {
    uninstall_stop_macos
    stop_leftovers roomlerd 20
    # A companion the person opened from Finder runs under LaunchServices,
    # which no bootout reaches.
    stop_leftovers roomler-desktop 20
    if [ "$KEEP_CONFIG" != 1 ]; then
        # The two grants, while the bundle that names them is still there to
        # resolve: a fresh install then asks again, instead of showing a toggle
        # that is on for a binary that is gone.
        for svc in ScreenCapture Accessibility; do
            as_root tccutil reset "$svc" com.roomler.agent >/dev/null 2>&1 ||
                warn "could not reset the $svc grant (tccutil reset $svc com.roomler.agent)"
        done
    fi
    agents=""
    while read -r name home; do
        case "$home" in ''|/) continue ;; esac
        agents="$agents
$home/Library/LaunchAgents/com.roomler.agent.plist
$home/Library/LaunchAgents/com.roomler.desktop.plist"
    done <<EOF
$(local_accounts)
EOF
    # /Library/LaunchAgents too: no .pkg places them there, but a plist left
    # there by hand loads for EVERY login, against a missing binary.
    # RETIRED-NAME-ANCHOR(6): the pre-rc.457 /Applications bundle the .pkg
    # postinstall also sweeps, and the CLI's legacy-name symlink that
    # install_tunnel_tarball creates.
    remove_paths /Library/LaunchDaemons/com.roomler.daemon.plist \
        /Library/LaunchDaemons/com.roomler.update.plist \
        /Library/LaunchAgents/com.roomler.agent.plist \
        /Library/LaunchAgents/com.roomler.desktop.plist /Library/Roomler \
        /Applications/Roomler.app /Applications/roomler-agent.app \
        /usr/local/bin/roomler /usr/local/bin/roomlerd /usr/local/bin/roomler-tunnel \
        /private/var/tmp/roomler-update-check /var/run/roomler
    remove_listed "$agents"
    for id in $(pkgutil --pkgs 2>/dev/null | grep '^com\.roomler\.' || true); do
        if as_root pkgutil --forget "$id" >/dev/null 2>&1; then
            say "forgot the package receipt $id"
        else
            uninstall_failed "forget the package receipt $id"
        fi
    done
    if [ "$KEEP_CONFIG" = 1 ]; then
        say "keeping the config (--keep-config)"
        return 0
    fi
    accounts="$(uninstall_accounts)"
    list="$(for a in $accounts root; do account_config_paths "$(home_of "$a")"; done)"
    # /etc/roomler holds the root half's credential; the logs follow it.
    # RETIRED-NAME-ANCHOR: the pre-rename system config and log dirs, which
    # the .pkg postinstall migrates but never deletes.
    remove_paths /etc/roomler /etc/roomler-agent /var/log/roomler /var/log/roomler-agent \
        /tmp/roomlerd.out.log /tmp/roomlerd.err.log \
        /tmp/roomler-desktop.out.log /tmp/roomler-desktop.err.log
    remove_listed "$list"
    report_other_config "$accounts"
}

uninstall_finish() {
    if [ -n "$UNINSTALL_FAILED" ]; then
        echo "error: the uninstall did not complete:$UNINSTALL_FAILED" >&2
        exit 1
    fi
    if [ "$KEEP_CONFIG" = 1 ]; then
        say "Roomler is removed from this machine; its config is kept."
    else
        say "Roomler is removed from this machine."
    fi
    say "Now remove the device in the dashboard (Devices → remove): that revokes its"
    say "  credential and releases its network address."
    if [ "$OS" = Darwin ]; then
        say "  A Mac that ran the root half is TWO devices there: remove both."
    fi
    say "done."
    exit 0
}

# #3881 — the release the download came from, as the server's feed names it,
# and the installed daemon's own --version: information for the person and for
# the labs that read this output. The feed's tag and the binary's answer are
# printed only when they fit a small alphabet and 64 characters, and in fixed
# words otherwise, so neither can write terminal control. Nothing here changes
# a command the script runs or its exit code.
fits_alphabet() {
    case "$1" in
        '' | *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._+-]*) return 1 ;;
    esac
    [ "${#1}" -le 64 ]
}

say_unreadable() {
    say "$1: unreadable (empty, over 64 characters, or outside A-Z a-z 0-9 . _ + -)"
}

# The release that holds the asset the download takes: asset_field_for takes
# the first asset over the WHOLE feed whose name matches $2, so when the newest
# release lacks this host's file, an older release's is downloaded and named.
# The asset is found in the caller's locale, as asset_field_for finds it; the
# climb to its release's line runs in the C locale (where no byte hides a line)
# and passes over asset lines (a name, then a URL) only. A line that does not
# start with "tag_name" and close its quote is unreadable, never another's tag.
name_release() {
    RELEASE_TAG=""
    nr_tag=""
    nr_line="$(tr '{' '\n' < "$1" \
        | grep -n '"name":"[^"]*'"$2"'"' \
        | grep '"browser_download_url":"[^"]*"' \
        | head -n 1 | cut -d: -f1)" || nr_line=""
    if [ -n "$nr_line" ] && [ "$nr_line" -gt 1 ]; then
        nr_tag="$(LC_ALL=C; export LC_ALL; tr '{' '\n' < "$1" \
            | head -n "$((nr_line - 1))" \
            | grep -v '^"name":"[^"]*","browser_download_url":"' \
            | tail -n 1 \
            | sed -n 's/^"tag_name":"\([^"]*\)".*/\1/p')" || nr_tag=""
    fi
    if fits_alphabet "$nr_tag"; then
        RELEASE_TAG="$nr_tag"
        say "release named by the server's feed: $nr_tag"
    else
        say_unreadable "release named by the server's feed"
    fi
}

# After an install, the installed daemon's own --version, with stdin from
# /dev/null (in the one-liner, stdin is the rest of this script). Download-only
# installs nothing; the tunnel role's CLI names itself (require_tunnel_cli).
report_installed_version() {
    if [ "$ROLE" != daemon ]; then
        return 0
    fi
    if [ "$DOWNLOAD_ONLY" = 1 ]; then
        say "installed daemon's own --version: none (download-only installs nothing)"
        return 0
    fi
    riv_bin=/usr/bin/roomlerd
    if [ "$OS" = Darwin ]; then
        riv_bin="$MACOS_DAEMON_BIN"
    fi
    riv_rc=0
    riv_out="$("$riv_bin" --version </dev/null 2>/dev/null)" || riv_rc=$?
    if [ "$riv_rc" != 0 ]; then
        say "installed daemon's own --version: no answer ($riv_bin --version exited $riv_rc)"
    elif [ -z "$riv_out" ]; then
        say "installed daemon's own --version: no answer ($riv_bin --version printed nothing)"
    else
        riv_ver="$(printf '%s\n' "$riv_out" | head -n 1)" || riv_ver=""
        riv_ver="${riv_ver#roomlerd }"
        if fits_alphabet "$riv_ver"; then
            say "installed daemon's own --version: $riv_ver"
            if [ -n "${RELEASE_TAG:-}" ] && [ "${RELEASE_TAG#agent-v}" != "$riv_ver" ]; then
                say "NOTE: the installed daemon's $riv_ver differs from the release this script resolved, $RELEASE_TAG"
            fi
        else
            say_unreadable "installed daemon's own --version"
        fi
    fi
}

# #3919 — a version a binary printed, for the lines that name one elsewhere (a
# running per-user daemon's, the tunnel CLI's): as it came when it fits the
# alphabet (once a leading $2, if given, is set aside), fixed words otherwise.
# Only what is printed passes here: comparisons use the answers as they came.
printable_version() {
    if fits_alphabet "${1#"${2:-}"}"; then
        printf '%s\n' "$1"
    else
        printf '%s\n' "a version that is unreadable (empty, over 64 characters, or outside A-Z a-z 0-9 . _ + -)"
    fi
}

# ─── main ───────────────────────────────────────────────────────────────────

if [ "$UNINSTALL" = 1 ]; then
    say "roomler install.sh — uninstall os=$OS"
    case "$OS" in
        Linux) uninstall_linux ;;
        Darwin) uninstall_macos ;;
    esac
    uninstall_finish
fi

HALF=""
[ "$PRIV_STEPS" = 1 ] && HALF=" half=privileged"
[ "$USER_STEPS" = 1 ] && HALF=" half=user"
[ "$PAIR" = 1 ] && HALF="$HALF enroll=pair"
say "roomler install.sh — role=$ROLE os=$OS server=$SERVER$HALF"

# FR-129 B0 — the user half is the tail of a daemon install, run on its own
# as the person after the privileged half and the caller's own enroll.
if [ "$USER_STEPS" = 1 ]; then
    case "$OS" in
        Linux)  user_steps_linux ;;
        Darwin) user_steps_macos ;;
    esac
    say "done."
    exit 0
fi

case "$ROLE/$OS" in
    # FR-27 — the companion AFTER the daemon: it depends on `roomlerd` (the
    # .deb literally Depends on it), and it reuses the release listing the
    # daemon step already fetched.
    daemon/Linux)  install_daemon_linux; install_desktop_linux ;;
    daemon/Darwin) install_daemon_macos ;;
    tunnel/Linux)  install_tunnel_linux ;;
    tunnel/Darwin) install_tunnel_macos ;;
esac

if [ "$PRIV_STEPS" = 1 ]; then
    if [ "$SYSTEM" = 1 ]; then
        say "privileged steps done — a --system install has no user half"
    elif [ "$ONE_ROW" = 1 ]; then
        say "privileged steps done — a one-row Mac has no user half: its root service starts the screen worker"
    else
        say "privileged steps done. Next, as the person: enroll in your own process, then install.sh --user-steps --role daemon"
    fi
fi

report_installed_version
say "done."
# ⚠️ #3931 — the WHOLE script is this one function, main, from `main() {`
# below the header's comments to the brace below, and the last line is its
# only call. So the shell has read every byte of the script before the first
# command runs, however the script reaches it:
#   - piped from curl, the script is the shell's stdin, which bash reads one
#     byte at a time and dash 8 KiB at a time. A command that read its stdin
#     ate the lines the shell had not read yet, and the shell went on without
#     them, often to exit 0 (#3917, #3924, #3930, #3926 guarded their calls).
#   - a download cut short either does not parse (the brace never closes) or
#     never reaches the call, so it runs nothing at all.
# main's first statement gives the shell /dev/null as its stdin, so whatever
# it starts reads an end of file in every mode: piped, from a file (where
# stdin is the person's terminal) and from the wizard. Never script text, and
# never keystrokes. What the script asks a person goes to the terminal device
# (/dev/tty), as sudo's password prompt and the pairing's "Join …?" do. The
# </dev/null on single calls stays: each still says so where it is.
# Keep it so:
#   - nothing after the last line. Dash runs bytes that arrive in the same
#     read as the call, and so does any shell that runs the script from a
#     file. The exit below keeps them from running, whatever path main takes.
#   - call main as a plain command, never `main || …`, `if main` or `! main`:
#     each turns set -e off for the whole script.
exit
}
main "$@"
