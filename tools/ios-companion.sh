#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Solo-developer CLI for the native iOS Quack Companion app.
# Usage:
#   ./tools/ios-companion.sh doctor                       # Verify Xcode, signing, ASC key, Simulator & iPhone
#   ./tools/ios-companion.sh setup-signing                # 30-second wizard creating gitignored LocalSigning.xcconfig
#   ./tools/ios-companion.sh gen                          # Generate Xcode project via xcodegen
#   ./tools/ios-companion.sh test                         # Run QuackKit swift test + iOS Simulator tests
#   ./tools/ios-companion.sh build                        # Build iOS Simulator debug app
#   ./tools/ios-companion.sh run [--demo|--live]          # Build & launch on iOS Simulator
#   ./tools/ios-companion.sh device [--udid <id>]         # Build, install & launch wirelessly on a paired iPhone
#   ./tools/ios-companion.sh sim-screenshots [out_dir]    # Capture demo screenshots on Simulator
#   ./tools/ios-companion.sh archive                      # Archive Release .xcarchive
#   ./tools/ios-companion.sh testflight                   # Auto-bump build #, archive & upload to TestFlight

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
IOS_DIR="$ROOT_DIR/ios/QuackCompanion"
PROJECT_FILE="$IOS_DIR/QuackCompanion.xcodeproj"
LOCAL_SIGNING="$IOS_DIR/Config/LocalSigning.xcconfig"
if [[ ! -f "$LOCAL_SIGNING" ]]; then
    COMMON_GIT_DIR="$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)"
    if [[ -n "$COMMON_GIT_DIR" && -f "$COMMON_GIT_DIR/../ios/QuackCompanion/Config/LocalSigning.xcconfig" ]]; then
        LOCAL_SIGNING="$COMMON_GIT_DIR/../ios/QuackCompanion/Config/LocalSigning.xcconfig"
    fi
fi
FFI_XCFRAMEWORK="$IOS_DIR/Frameworks/QuackAgentFFI.xcframework"
SCHEME="QuackCompanion"
SIM_NAME="${QUACK_IOS_SIMULATOR:-iPhone 17 Pro}"
BUILD_DIR="$IOS_DIR/build"
ASC_ENV_FILE="${QUACK_ASC_ENV:-$HOME/.appstoreconnect/quack.env}"

require_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required tool '$1' not found in PATH" >&2
        exit 1
    fi
}

load_optional_asc_env() {
    if [[ -f "$ASC_ENV_FILE" ]]; then
        # Load only ASC_* keys safely without executing arbitrary shell code.
        while IFS='=' read -r raw_key raw_val; do
            case "$raw_key" in
                ASC_KEY_PATH|ASC_KEY_ID|ASC_ISSUER_ID)
                    if [[ -z "${!raw_key:-}" ]]; then
                        local cleaned="${raw_val%\"}"
                        cleaned="${cleaned#\"}"
                        cleaned="${cleaned%\'}"
                        cleaned="${cleaned#\'}"
                        cleaned="${cleaned/#\~/$HOME}"
                        export "$raw_key=$cleaned"
                    fi
                    ;;
            esac
        done < <(grep -E '^(ASC_KEY_PATH|ASC_KEY_ID|ASC_ISSUER_ID)=' "$ASC_ENV_FILE" || true)
    fi
}

read_xcconfig_var() {
    local file="$1"
    local key="$2"
    [[ -f "$file" ]] || return 1
    awk -F'=' -v k="$key" '
        $0 ~ "^[[:space:]]*" k "[[:space:]]*=" {
            val = substr($0, index($0, "=") + 1)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", val)
            print val
            exit
        }
    ' "$file"
}

effective_bundle_id() {
    local prefix="org.projectquack"
    local override
    override="$(read_xcconfig_var "$LOCAL_SIGNING" "QUACK_BUNDLE_ID_PREFIX" || true)"
    if [[ -n "$override" ]]; then
        prefix="$override"
    fi
    echo "${prefix}.companion"
}

effective_project_build_floor() {
    awk -F':' '/CURRENT_PROJECT_VERSION:/ { gsub(/[^0-9]/, "", $2); print $2; exit }' "$IOS_DIR/project.yml" || echo "1"
}

resolve_sim_udid() {
    local udid
    udid="$(xcrun simctl list devices available -j | python3 -c '
import json, sys
data = json.load(sys.stdin)
preferred = sys.argv[1]
candidates = []
for runtime, devices in data.get("devices", {}).items():
    if "iOS" not in runtime:
        continue
    for d in devices:
        if d.get("isAvailable"):
            candidates.append((runtime, d.get("name", ""), d.get("udid", "")))
for _, name, udid in candidates:
    if name == preferred:
        print(udid)
        sys.exit(0)
for _, name, udid in candidates:
    if "iPhone" in name:
        print(udid)
        sys.exit(0)
sys.exit(1)
' "$SIM_NAME")"
    if [[ -z "$udid" ]]; then
        echo "error: no available iOS Simulator found (wanted '$SIM_NAME')" >&2
        exit 1
    fi
    echo "$udid"
}

resolve_physical_device() {
    local requested="${1:-}"
    local tmp_json
    tmp_json="$(mktemp "${TMPDIR:-/tmp}/quack-devicectl.XXXXXX.json")"
    trap 'rm -f "$tmp_json"' RETURN
    xcrun devicectl list devices --json-output "$tmp_json" >/dev/null 2>&1
    python3 -c '
import json, sys
data = json.load(open(sys.argv[1]))
wanted = sys.argv[2].strip()
devices = data.get("result", {}).get("devices", [])
for dev in devices:
    hw = dev.get("hardwareProperties", {})
    props = dev.get("deviceProperties", {})
    conn = dev.get("connectionProperties", {})
    if hw.get("platform") != "iOS" or hw.get("reality") != "physical":
        continue
    udid = hw.get("udid") or ""
    ctl_id = dev.get("identifier") or ""
    name = props.get("name") or "iPhone"
    if wanted and wanted not in (udid, ctl_id, name):
        continue
    if conn.get("pairingState") == "paired":
        dev_mode = props.get("developerModeStatus") or "unknown"
        tunnel = conn.get("tunnelState") or "unknown"
        print(f"{udid}\t{ctl_id}\t{name}\t{dev_mode}\t{tunnel}")
        sys.exit(0)
sys.exit(1)
' "$tmp_json" "$requested"
}

cmd_doctor() {
    load_optional_asc_env
    echo "==> Quack Companion iOS Doctor"
    if command -v xcodebuild >/dev/null 2>&1; then
        echo "  [ok] Xcode: $(xcodebuild -version | tr '\n' ' ' | sed 's/[[:space:]]*$//')"
    else
        echo "  [!!] Xcode CLI missing"
    fi
    if command -v xcodegen >/dev/null 2>&1; then
        echo "  [ok] xcodegen: $(xcodegen --version | head -n 1)"
    else
        echo "  [!!] xcodegen missing (brew install xcodegen)"
    fi
    echo "  [ok] Bundle ID: $(effective_bundle_id)"

    local team_id
    team_id="$(read_xcconfig_var "$LOCAL_SIGNING" "DEVELOPMENT_TEAM" || true)"
    if [[ -f "$LOCAL_SIGNING" && -n "$team_id" && "$team_id" != "YOUR_TEAM_ID" ]]; then
        echo "  [ok] LocalSigning.xcconfig configured (team set)"
    else
        echo "  [--] LocalSigning.xcconfig missing -> run: ./tools/ios-companion.sh setup-signing"
    fi

    local id_count
    id_count="$(security find-identity -v -p codesigning 2>/dev/null | grep -c "Apple Development" || true)"
    echo "  [$( [[ "$id_count" -gt 0 ]] && echo ok || echo -- )] Keychain Apple Development identities: $id_count"

    if [[ -n "${ASC_KEY_PATH:-}" && -n "${ASC_KEY_ID:-}" && -n "${ASC_ISSUER_ID:-}" ]]; then
        if [[ -f "$ASC_KEY_PATH" ]]; then
            echo "  [ok] App Store Connect API key ready (Cloud-Managed TestFlight enabled)"
        else
            echo "  [!!] ASC_KEY_PATH points to missing file: $ASC_KEY_PATH"
        fi
    else
        echo "  [--] App Store Connect API key not configured (optional; set ASC_KEY_PATH/ASC_KEY_ID/ASC_ISSUER_ID or $ASC_ENV_FILE)"
    fi

    local sim_udid
    sim_udid="$(resolve_sim_udid 2>/dev/null || true)"
    if [[ -n "$sim_udid" ]]; then
        echo "  [ok] iOS Simulator ready ($SIM_NAME)"
    else
        echo "  [!!] No iOS Simulator runtime found"
    fi

    local dev_line
    dev_line="$(resolve_physical_device "" 2>/dev/null || true)"
    if [[ -n "$dev_line" ]]; then
        local dev_name
        dev_name="$(echo "$dev_line" | cut -f3)"
        echo "  [ok] Paired physical iPhone detected: $dev_name"
    else
        echo "  [--] No paired physical iPhone visible via devicectl"
    fi
}

cmd_setup_signing() {
    echo "==> Quack Companion Signing Setup"
    local detected_team=""
    # Prefer the active signed-in Xcode provisioning team over older Keychain certs.
    detected_team="$(python3 - <<'PY' 2>/dev/null || true
import plistlib, re, subprocess
p = subprocess.run(["defaults", "export", "com.apple.dt.Xcode", "-"], capture_output=True)
if p.returncode == 0:
    d = plistlib.loads(p.stdout)
    candidates = []
    last_id = str(d.get("IDEProvisioningTeamManagerLastSelectedTeamID") or "")
    if re.fullmatch(r"[A-Z0-9]{10}", last_id):
        candidates.append(last_id)
    teams = d.get("IDEProvisioningTeamByIdentifier") or {}
    if isinstance(teams, dict):
        for val in teams.values():
            items = val if isinstance(val, list) else [val]
            for item in items:
                if isinstance(item, dict):
                    tid = str(item.get("teamID") or "")
                    if re.fullmatch(r"[A-Z0-9]{10}", tid):
                        candidates.append(tid)
    if candidates:
        print(candidates[0])
PY
)"
    if [[ -z "$detected_team" ]]; then
        detected_team="$(security find-identity -v -p codesigning 2>/dev/null \
            | sed -nE 's/.*Apple Development:.*\(([A-Z0-9]{10})\).*/\1/p' \
            | head -n 1 || true)"
    fi

    local current_team
    current_team="$(read_xcconfig_var "$LOCAL_SIGNING" "DEVELOPMENT_TEAM" || true)"
    local default_team="${detected_team:-$current_team}"
    local current_prefix
    current_prefix="$(read_xcconfig_var "$LOCAL_SIGNING" "QUACK_BUNDLE_ID_PREFIX" || true)"
    local default_prefix="${current_prefix:-org.projectquack}"

    local team_id="$default_team"
    local bundle_prefix="$default_prefix"

    if [[ -t 0 ]]; then
        read -r -p "Apple Developer Team ID [${default_team:-YOUR_TEAM_ID}]: " input_team
        team_id="${input_team:-$default_team}"
        read -r -p "Bundle ID prefix [${default_prefix}]: " input_prefix
        bundle_prefix="${input_prefix:-$default_prefix}"
    fi

    if [[ -z "$team_id" ]]; then
        echo "error: could not detect a Team ID automatically; re-run interactively and enter your 10-character Apple Team ID." >&2
        exit 1
    fi

    cat >"$LOCAL_SIGNING" <<EOF
// SPDX-License-Identifier: GPL-3.0-or-later
// Local gitignored Apple signing config generated by tools/ios-companion.sh setup-signing.

DEVELOPMENT_TEAM = $team_id
QUACK_BUNDLE_ID_PREFIX = $bundle_prefix
CODE_SIGN_STYLE = Automatic
EOF

    echo "==> Wrote $LOCAL_SIGNING (gitignored)"
    echo "    Bundle ID: ${bundle_prefix}.companion"
    echo "    Next:"
    echo "      ./tools/ios-companion.sh device      # install wirelessly on your iPhone"
    echo "      ./tools/ios-companion.sh testflight  # build & upload to TestFlight"
}

ensure_rust_ffi() {
    local mode="${1:-sim}"
    if [[ "$mode" == "full" ]]; then
        if [[ ! -d "$FFI_XCFRAMEWORK/ios-arm64" || ! -d "$FFI_XCFRAMEWORK/ios-arm64-simulator" ]]; then
            "$ROOT_DIR/tools/build-ios-ffi.sh"
        fi
    else
        if [[ ! -d "$FFI_XCFRAMEWORK" ]]; then
            "$ROOT_DIR/tools/build-ios-ffi.sh" --debug --sim-only
        fi
    fi
}

cmd_gen() {
    require_cmd xcodegen
    ensure_rust_ffi "${1:-sim}"
    (cd "$IOS_DIR" && xcodegen generate)
}

cmd_test() {
    require_cmd swift
    echo "==> Running QuackKit SwiftPM tests (macOS host)"
    (cd "$IOS_DIR" && swift test)

    cmd_gen
    mkdir -p "$BUILD_DIR"
    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local log_file="$BUILD_DIR/xcodebuild-test.log"
    echo "==> Running QuackCompanionTests on Simulator ($SIM_NAME / $sim_udid)"
    local status=0
    xcodebuild test \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -destination "platform=iOS Simulator,id=$sim_udid" \
        -derivedDataPath "$BUILD_DIR/DerivedData" \
        CODE_SIGNING_ALLOWED=NO \
        >"$log_file" 2>&1 || status=$?
    grep -E '(error:|warning:|TEST SUCCEEDED|TEST FAILED|Test run with|passed after|failed after|Testing failed)' "$log_file" || true
    if [[ "$status" -ne 0 ]]; then
        echo "error: xcodebuild test failed (exit $status); tail of $log_file:" >&2
        tail -n 60 "$log_file" >&2
        return "$status"
    fi
}

cmd_build() {
    cmd_gen
    mkdir -p "$BUILD_DIR"
    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local log_file="$BUILD_DIR/xcodebuild-build.log"
    echo "==> Building $SCHEME for iOS Simulator ($SIM_NAME / $sim_udid)"
    local status=0
    xcodebuild build \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Debug \
        -destination "platform=iOS Simulator,id=$sim_udid" \
        -derivedDataPath "$BUILD_DIR/DerivedData" \
        CODE_SIGNING_ALLOWED=NO \
        >"$log_file" 2>&1 || status=$?
    grep -E '(error:|warning:|BUILD SUCCEEDED|BUILD FAILED)' "$log_file" || true
    if [[ "$status" -ne 0 ]]; then
        echo "error: xcodebuild build failed (exit $status); tail of $log_file:" >&2
        tail -n 60 "$log_file" >&2
        return "$status"
    fi
}

cmd_run() {
    local demo_mode="1"
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --live) demo_mode="0" ;;
            --demo) demo_mode="1" ;;
            *) echo "error: unknown flag '$1' (expected --demo or --live)" >&2; exit 2 ;;
        esac
        shift
    done
    cmd_build
    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local app_path="$BUILD_DIR/DerivedData/Build/Products/Debug-iphonesimulator/QuackCompanion.app"
    local bundle_id
    bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app_path/Info.plist")"
    xcrun simctl boot "$sim_udid" >/dev/null 2>&1 || true
    open -a Simulator >/dev/null 2>&1 || true
    xcrun simctl install "$sim_udid" "$app_path"
    xcrun simctl terminate "$sim_udid" "$bundle_id" >/dev/null 2>&1 || true
    if [[ "$demo_mode" == "1" ]]; then
        xcrun simctl launch "$sim_udid" "$bundle_id" --demo-mode >/dev/null
        echo "==> Launched $bundle_id in Demo Mode on $SIM_NAME"
    else
        xcrun simctl launch "$sim_udid" "$bundle_id" >/dev/null
        echo "==> Launched $bundle_id (live Wi-Fi mode) on $SIM_NAME"
    fi
}

cmd_device() {
    local requested=""
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --udid) shift; requested="${1:-}" ;;
            *) requested="$1" ;;
        esac
        shift || true
    done

    if [[ ! -f "$LOCAL_SIGNING" ]]; then
        echo "error: missing $LOCAL_SIGNING" >&2
        echo "run: ./tools/ios-companion.sh setup-signing" >&2
        exit 1
    fi

    local dev_line
    dev_line="$(resolve_physical_device "$requested" || true)"
    if [[ -z "$dev_line" ]]; then
        echo "error: no paired physical iPhone found via xcrun devicectl list devices" >&2
        exit 1
    fi
    local udid ctl_id dev_name dev_mode tunnel_state
    udid="$(echo "$dev_line" | cut -f1)"
    ctl_id="$(echo "$dev_line" | cut -f2)"
    dev_name="$(echo "$dev_line" | cut -f3)"
    dev_mode="$(echo "$dev_line" | cut -f4)"
    tunnel_state="$(echo "$dev_line" | cut -f5)"

    if [[ "$tunnel_state" == "connected" && "$dev_mode" == "disabled" ]]; then
        echo "error: Developer Mode is disabled on $dev_name." >&2
        echo "enable it once on iPhone: Settings -> Privacy & Security -> Developer Mode -> On" >&2
        exit 1
    fi

    cmd_gen full
    mkdir -p "$BUILD_DIR"
    local log_file="$BUILD_DIR/xcodebuild-device.log"
    echo "==> Building $SCHEME for $dev_name"
    local status=0
    xcodebuild build \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Debug \
        -destination "platform=iOS,id=$udid" \
        -derivedDataPath "$BUILD_DIR/DerivedData-Device" \
        -xcconfig "$LOCAL_SIGNING" \
        -allowProvisioningUpdates \
        -allowProvisioningDeviceRegistration \
        >"$log_file" 2>&1 || status=$?
    grep -E '(error:|warning:|BUILD SUCCEEDED|BUILD FAILED)' "$log_file" || true
    if [[ "$status" -ne 0 ]]; then
        echo "error: device build failed (exit $status); tail of $log_file:" >&2
        tail -n 60 "$log_file" >&2
        return "$status"
    fi

    local app_path="$BUILD_DIR/DerivedData-Device/Build/Products/Debug-iphoneos/QuackCompanion.app"
    local bundle_id
    bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app_path/Info.plist")"
    echo "==> Installing onto $dev_name"
    xcrun devicectl device install app --device "$ctl_id" "$app_path"
    echo "==> Launching $bundle_id on $dev_name"
    xcrun devicectl device process launch --device "$ctl_id" "$bundle_id" || true
}

cmd_sim_screenshots() {
    local out_dir="${1:-$ROOT_DIR/out/ios-screenshots}"
    mkdir -p "$out_dir"
    cmd_build

    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local app_path="$BUILD_DIR/DerivedData/Build/Products/Debug-iphonesimulator/QuackCompanion.app"
    if [[ ! -d "$app_path" ]]; then
        echo "error: built app not found at $app_path" >&2
        exit 1
    fi

    local bundle_id
    bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app_path/Info.plist")"

    echo "==> Booting Simulator $SIM_NAME ($sim_udid)"
    xcrun simctl boot "$sim_udid" >/dev/null 2>&1 || true
    xcrun simctl bootstatus "$sim_udid" -b
    xcrun simctl status_bar "$sim_udid" override \
        --time "9:41" \
        --dataNetwork wifi \
        --wifiMode active \
        --wifiBars 3 \
        --cellularMode active \
        --cellularBars 4 \
        --batteryState charged \
        --batteryLevel 100

    xcrun simctl install "$sim_udid" "$app_path"

    local scenes=(
        "flock:citrus"
        "pairing:citrus"
        "display:citrus"
        "display:alabaster"
        "display:lagoon"
        "display:night"
        "photos:citrus"
        "accounts:citrus"
        "history:citrus"
    )

    for spec in "${scenes[@]}"; do
        local screen="${spec%%:*}"
        local palette="${spec##*:}"
        local target_png="$out_dir/${screen}-${palette}.png"
        echo "==> Capturing $screen ($palette) -> $target_png"
        xcrun simctl terminate "$sim_udid" "$bundle_id" >/dev/null 2>&1 || true
        xcrun simctl launch "$sim_udid" "$bundle_id" \
            --demo-mode \
            --demo-screen "$screen" \
            --demo-palette "$palette" >/dev/null
        sleep 2.6
        xcrun simctl io "$sim_udid" screenshot "$target_png" >/dev/null
    done

    xcrun simctl terminate "$sim_udid" "$bundle_id" >/dev/null 2>&1 || true
    xcrun simctl status_bar "$sim_udid" clear >/dev/null 2>&1 || true
    echo "==> Saved screenshots to $out_dir"
    ls -la "$out_dir"
}

cmd_archive() {
    if [[ ! -f "$LOCAL_SIGNING" ]]; then
        echo "error: missing $LOCAL_SIGNING" >&2
        echo "run: ./tools/ios-companion.sh setup-signing" >&2
        exit 1
    fi
    cmd_gen full
    mkdir -p "$BUILD_DIR"
    local archive_args=("$@")
    xcodebuild archive \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Release \
        -destination "generic/platform=iOS" \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -xcconfig "$LOCAL_SIGNING" \
        -allowProvisioningUpdates \
        "${archive_args[@]}"
}

cmd_testflight() {
    load_optional_asc_env
    if [[ ! -f "$LOCAL_SIGNING" ]]; then
        echo "error: missing $LOCAL_SIGNING" >&2
        echo "run: ./tools/ios-companion.sh setup-signing" >&2
        exit 1
    fi

    local bundle_id
    bundle_id="$(effective_bundle_id)"
    local export_plist="$IOS_DIR/Config/ExportOptions-TestFlight.plist"
    local archive_args=()
    local export_args=()

    if [[ -n "${ASC_KEY_PATH:-}" && -n "${ASC_KEY_ID:-}" && -n "${ASC_ISSUER_ID:-}" ]]; then
        local floor next_build
        floor="$(effective_project_build_floor)"
        echo "==> Querying App Store Connect for next build number ($bundle_id)"
        next_build="$(python3 "$ROOT_DIR/tools/asc-next-build-number.py" \
            --bundle-id "$bundle_id" \
            --floor "$floor")"
        echo "==> Archiving $bundle_id build #$next_build (Apple Cloud-Managed Signing)"
        # Ad-hoc archive + cloud-managed export matches zero-.p12 solo-dev TestFlight signing.
        archive_args=(
            "CURRENT_PROJECT_VERSION=$next_build"
            "CODE_SIGN_STYLE=Manual"
            "CODE_SIGN_IDENTITY=-"
            "AD_HOC_CODE_SIGNING_ALLOWED=YES"
            "CODE_SIGNING_REQUIRED=NO"
        )
        export_args=(
            -authenticationKeyPath "$ASC_KEY_PATH"
            -authenticationKeyID "$ASC_KEY_ID"
            -authenticationKeyIssuerID "$ASC_ISSUER_ID"
        )
        mkdir -p "$BUILD_DIR"
        export_plist="$BUILD_DIR/ExportOptions-TestFlight.generated.plist"
        sed 's|<key>manageAppVersionAndBuildNumber</key>|<key>manageAppVersionAndBuildNumber</key><!--managed-->|' \
            "$IOS_DIR/Config/ExportOptions-TestFlight.plist" \
            | python3 -c '
import sys
text = sys.stdin.read().replace(
    "<key>manageAppVersionAndBuildNumber</key><!--managed-->\n\t<true/>",
    "<key>manageAppVersionAndBuildNumber</key>\n\t<false/>"
)
sys.stdout.write(text)
' >"$export_plist"
    else
        echo "==> Archiving $bundle_id with local Xcode signing (set ASC_KEY_PATH/ASC_KEY_ID/ASC_ISSUER_ID for 1-command headless uploads)"
    fi

    cmd_archive "${archive_args[@]}"

    echo "==> Exporting & uploading to TestFlight"
    xcodebuild -exportArchive \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -exportPath "$BUILD_DIR/TestFlightExport" \
        -exportOptionsPlist "$export_plist" \
        -allowProvisioningUpdates \
        "${export_args[@]}"
}

case "${1:-}" in
    doctor) cmd_doctor ;;
    setup-signing) cmd_setup_signing ;;
    gen) cmd_gen ;;
    test) cmd_test ;;
    build) cmd_build ;;
    run) shift; cmd_run "$@" ;;
    device) shift; cmd_device "$@" ;;
    sim-screenshots) shift; cmd_sim_screenshots "${1:-}" ;;
    archive) shift; cmd_archive "$@" ;;
    testflight) cmd_testflight ;;
    *)
        echo "Usage: $0 {doctor|setup-signing|gen|test|build|run [--demo|--live]|device [--udid <id>]|sim-screenshots [out_dir]|archive|testflight}" >&2
        exit 2
        ;;
esac
