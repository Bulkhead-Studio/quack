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
#   ./tools/ios-companion.sh device [--udid <id>] [--install-only] # Build, install & launch wirelessly on a paired iPhone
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

use_satellites() {
    [[ "${SATELLITES_DISABLE:-0}" != "1" ]] && command -v satellites >/dev/null 2>&1
}

resolve_derived_data_dir() {
    local fallback="$1"
    if use_satellites; then
        (cd "$IOS_DIR" && satellites build-folder)
    else
        echo "$fallback"
    fi
}

run_heavy() {
    local timeout="${QUACK_BUILD_TIMEOUT:-3600}"
    if use_satellites; then
        satellites heavy-slot -- satellites capped-run --time "$timeout" -- "$@"
    else
        "$@"
    fi
}

ASC_TMP_DIR=""
ASC_AUTH_ARGS=()
cleanup_asc_tmp() {
    if [[ -n "${ASC_TMP_DIR:-}" && -d "$ASC_TMP_DIR" ]]; then
        rm -rf "$ASC_TMP_DIR"
    fi
}
trap cleanup_asc_tmp EXIT

load_optional_asc_env() {
    if [[ -f "$ASC_ENV_FILE" ]]; then
        # Load only ASC_* keys safely without executing arbitrary shell code.
        while IFS='=' read -r raw_key raw_val; do
            case "$raw_key" in
                ASC_KEY_PATH|ASC_KEY_ID|ASC_ISSUER_ID|ASC_OP_VAULT|ASC_OP_ITEM)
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
        done < <(grep -E '^(ASC_KEY_PATH|ASC_KEY_ID|ASC_ISSUER_ID|ASC_OP_VAULT|ASC_OP_ITEM)=' "$ASC_ENV_FILE" || true)
    fi
}

prepare_asc_auth_args() {
    load_optional_asc_env
    ASC_AUTH_ARGS=()
    local key_path="${ASC_KEY_PATH:-$(read_xcconfig_var "$LOCAL_SIGNING" "ASC_KEY_PATH" || true)}"
    local key_id="${ASC_KEY_ID:-$(read_xcconfig_var "$LOCAL_SIGNING" "ASC_KEY_ID" || true)}"
    local issuer_id="${ASC_ISSUER_ID:-$(read_xcconfig_var "$LOCAL_SIGNING" "ASC_ISSUER_ID" || true)}"
    local op_vault="${ASC_OP_VAULT:-$(read_xcconfig_var "$LOCAL_SIGNING" "ASC_OP_VAULT" || true)}"
    local op_item="${ASC_OP_ITEM:-$(read_xcconfig_var "$LOCAL_SIGNING" "ASC_OP_ITEM" || true)}"

    if [[ -z "$key_path" && -n "$op_vault$op_item" ]]; then
        if [[ -z "$op_vault" || -z "$op_item" ]] || ! command -v op >/dev/null 2>&1; then
            echo "error: 1Password signing requires op, ASC_OP_VAULT and ASC_OP_ITEM" >&2
            return 1
        fi
        ASC_TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-asc.XXXXXX")"
        chmod 700 "$ASC_TMP_DIR"
        op item get "$op_item" --vault "$op_vault" --format json >"$ASC_TMP_DIR/item.json"
        local op_ref parsed_key_id parsed_issuer_id
        read -r op_ref parsed_key_id parsed_issuer_id < <(python3 - "$ASC_TMP_DIR/item.json" <<'PY'
import json, re, sys
d = json.load(open(sys.argv[1]))
fields = {
    (f.get("label") or "").strip().lower().replace("_", "-").replace(" ", "-"): (f.get("value") or "").strip()
    for f in d.get("fields", [])
    if f.get("value")
}
p8 = next((f for f in d.get("files", []) if (f.get("name") or "").endswith(".p8")), None)
if not p8:
    raise SystemExit("error: 1Password ASC item has no .p8 attachment")
ref = "op://{}/{}/{}".format(d["vault"]["id"], d["id"], p8["id"])
kid = fields.get("key-id", "")
if not kid:
    m = re.match(r"^AuthKey_([A-Z0-9]+)\.p8$", p8["name"])
    if m:
        kid = m.group(1)
iss = fields.get("issuer-id", "")
print(ref, kid or "-", iss or "-")
PY
)
        rm -f "$ASC_TMP_DIR/item.json"
        if [[ "$parsed_issuer_id" == "-" ]]; then parsed_issuer_id=""; fi
        key_id="${key_id:-$parsed_key_id}"
        issuer_id="${issuer_id:-$parsed_issuer_id}"
        if [[ -z "$op_ref" || ! "$key_id" =~ ^[A-Za-z0-9]+$ || -z "$issuer_id" ]]; then
            echo "error: incomplete App Store Connect item" >&2
            return 1
        fi
        key_path="$ASC_TMP_DIR/AuthKey_${key_id}.p8"
        op read "$op_ref" --out-file "$key_path" --force >/dev/null
        chmod 600 "$key_path"
    fi

    key_path="${key_path/#\~/$HOME}"
    export ASC_KEY_PATH="$key_path" ASC_KEY_ID="$key_id" ASC_ISSUER_ID="$issuer_id"
    if [[ -n "$key_path" && -n "$key_id" && -n "$issuer_id" ]]; then
        ASC_AUTH_ARGS=(
            -authenticationKeyPath "$key_path"
            -authenticationKeyID "$key_id"
            -authenticationKeyIssuerID "$issuer_id"
        )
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
    if [[ -n "${SIM_UDID:-}" ]]; then
        echo "$SIM_UDID"
        return 0
    fi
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
    prepare_asc_auth_args || echo "  [!!] ASC credentials incomplete"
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
            echo "  [!!] ASC_KEY_PATH points to a missing file"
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
            run_heavy "$ROOT_DIR/tools/build-ios-ffi.sh"
        fi
    elif [[ "$mode" == "device" ]]; then
        if [[ ! -d "$FFI_XCFRAMEWORK/ios-arm64" ]]; then
            run_heavy "$ROOT_DIR/tools/build-ios-ffi.sh" --device-only
        fi
    else
        if [[ ! -d "$FFI_XCFRAMEWORK/ios-arm64-simulator" ]]; then
            run_heavy "$ROOT_DIR/tools/build-ios-ffi.sh" --debug --sim-only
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
    (cd "$IOS_DIR" && run_heavy swift test)

    cmd_gen
    mkdir -p "$BUILD_DIR"
    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData")"
    local log_file="$BUILD_DIR/xcodebuild-test.log"
    local status=0
    if use_satellites && [[ -z "${SIM_UDID:-}" && -z "${QUACK_IOS_SIMULATOR:-}" ]]; then
        local workers="${TEST_WORKERS_MAX:-1}"
        local test_timeout="${QUACK_TEST_TIMEOUT:-1800}"
        local job_sim_args=()
        if [[ "${QUACK_SIM_SLIM:-0}" == "1" ]]; then
            job_sim_args+=(--slim)
        fi
        echo "==> Running QuackCompanionTests on disposable Simulator (satellites job-sim)"
        JOB_SIM_SLIM_EXCEPT="${JOB_SIM_SLIM_EXCEPT:-widgets,siri,photos}" \
            satellites heavy-slot -- satellites job-sim run quack-test ${job_sim_args[@]+"${job_sim_args[@]}"} -- \
            satellites capped-run --time "$test_timeout" -- \
            sh -c 'exec xcodebuild test -project "$1" -scheme "$2" -destination "platform=iOS Simulator,id=$SIM_UDID" -derivedDataPath "$3" -maximum-parallel-testing-workers "$4" -maximum-concurrent-test-simulator-destinations 1 CODE_SIGNING_ALLOWED=NO >"$5" 2>&1' \
            _ "$PROJECT_FILE" "$SCHEME" "$derived_data" "$workers" "$log_file" || status=$?
    else
        local sim_udid
        sim_udid="$(resolve_sim_udid)"
        local extra_test_args=()
        if use_satellites; then
            extra_test_args+=(
                -maximum-parallel-testing-workers "${TEST_WORKERS_MAX:-1}"
                -maximum-concurrent-test-simulator-destinations 1
            )
        fi
        echo "==> Running QuackCompanionTests on Simulator ($SIM_NAME / $sim_udid)"
        run_heavy xcodebuild test \
            -project "$PROJECT_FILE" \
            -scheme "$SCHEME" \
            -destination "platform=iOS Simulator,id=$sim_udid" \
            -derivedDataPath "$derived_data" \
            ${extra_test_args[@]+"${extra_test_args[@]}"} \
            CODE_SIGNING_ALLOWED=NO \
            >"$log_file" 2>&1 || status=$?
    fi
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
    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData")"
    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local log_file="$BUILD_DIR/xcodebuild-build.log"
    echo "==> Building $SCHEME for iOS Simulator ($SIM_NAME / $sim_udid)"
    local status=0
    run_heavy xcodebuild build \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Debug \
        -destination "platform=iOS Simulator,id=$sim_udid" \
        -derivedDataPath "$derived_data" \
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
    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData")"
    local app_path="$derived_data/Build/Products/Debug-iphonesimulator/QuackCompanion.app"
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
    local replace_duplicate=0
    local install_only=0
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --udid) shift; requested="${1:-}" ;;
            --replace-duplicate) replace_duplicate=1 ;;
            --install-only) install_only=1 ;;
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

    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData-Device")"
    local app_path="$derived_data/Build/Products/Debug-iphoneos/QuackCompanion.app"

    if [[ "$install_only" -eq 0 ]]; then
        cmd_gen device
        prepare_asc_auth_args
        mkdir -p "$BUILD_DIR"
        local log_file="$BUILD_DIR/xcodebuild-device.log"
        # Build and sign against generic/platform=iOS first so xcodebuild never stalls 60s
        # waiting on CoreDevice/DDI mount when the iPhone screen is locked; fall back to
        # the concrete device destination only when first-time UDID registration is needed.
        echo "==> Building $SCHEME for $dev_name (generic/platform=iOS)"
        local status=0
        run_heavy xcodebuild build \
            -project "$PROJECT_FILE" \
            -scheme "$SCHEME" \
            -configuration Debug \
            -destination "generic/platform=iOS" \
            -derivedDataPath "$derived_data" \
            -xcconfig "$LOCAL_SIGNING" \
            -allowProvisioningUpdates \
            -allowProvisioningDeviceRegistration \
            ${ASC_AUTH_ARGS[@]+"${ASC_AUTH_ARGS[@]}"} \
            >"$log_file" 2>&1 || status=$?
        if [[ "$status" -ne 0 ]] && grep -qiE '(not registered|isn.t registered|No profiles for|provisioning profile.*doesn.t include)' "$log_file"; then
            echo "==> Retrying build with concrete destination ($dev_name) for provisioning registration"
            status=0
            run_heavy xcodebuild build \
                -project "$PROJECT_FILE" \
                -scheme "$SCHEME" \
                -configuration Debug \
                -destination "platform=iOS,id=$udid" \
                -derivedDataPath "$derived_data" \
                -xcconfig "$LOCAL_SIGNING" \
                -allowProvisioningUpdates \
                -allowProvisioningDeviceRegistration \
                ${ASC_AUTH_ARGS[@]+"${ASC_AUTH_ARGS[@]}"} \
                >"$log_file" 2>&1 || status=$?
        fi
        grep -E '(error:|warning:|BUILD SUCCEEDED|BUILD FAILED)' "$log_file" || true
        if [[ "$status" -ne 0 ]]; then
            echo "error: device build failed (exit $status); tail of $log_file:" >&2
            tail -n 60 "$log_file" >&2
            return "$status"
        fi
    elif [[ ! -d "$app_path" ]]; then
        echo "error: --install-only requested but signed app is missing at $app_path" >&2
        echo "run: ./tools/ios-companion.sh device" >&2
        exit 1
    fi

    if xcrun devicectl device info lockState --device "$ctl_id" 2>/dev/null | grep -qiE 'passcodeRequired:[[:space:]]*true'; then
        echo "error: $dev_name is locked; signed app is ready at $app_path." >&2
        echo "unlock $dev_name and run: ./tools/ios-companion.sh device --install-only" >&2
        return 70
    fi
    local bundle_id display_name
    bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app_path/Info.plist")"
    display_name="$(/usr/libexec/PlistBuddy -c "Print :CFBundleDisplayName" "$app_path/Info.plist" 2>/dev/null || /usr/libexec/PlistBuddy -c "Print :CFBundleName" "$app_path/Info.plist")"
    case "$bundle_id" in
        studio.bulkhead.dev.*|com.example.*)
            echo "error: refusing to install fallback bundle ID '$bundle_id' onto $dev_name" >&2
            exit 1
            ;;
    esac

    # Single canonical Bundle ID guard: prevent duplicate side-by-side icons on physical iPhone.
    local apps_json
    apps_json="$(mktemp "${TMPDIR:-/tmp}/quack-device-apps.XXXXXX.json")"
    if xcrun devicectl device info apps --device "$ctl_id" --json-output "$apps_json" >/dev/null 2>&1; then
        local dup_ids
        dup_ids="$(python3 - "$apps_json" "$bundle_id" "$display_name" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
target_bid, target_name = sys.argv[2], sys.argv[3].strip().lower()
for app in data.get("result", {}).get("apps", []):
    bid = str(app.get("bundleIdentifier") or "")
    name = str(app.get("name") or "").strip().lower()
    if name == target_name and bid and bid != target_bid:
        print(bid)
PY
)"
        rm -f "$apps_json"
        if [[ -n "$dup_ids" ]]; then
            if [[ "$replace_duplicate" -eq 1 ]]; then
                while IFS= read -r dup_bid; do
                    [[ -n "$dup_bid" ]] || continue
                    echo "==> Removing duplicate developer install '$dup_bid' from $dev_name"
                    xcrun devicectl device uninstall app --device "$ctl_id" "$dup_bid"
                done <<<"$dup_ids"
            else
                echo "error: duplicate '$display_name' already installed under different bundle ID(s): $dup_ids" >&2
                echo "re-run with --replace-duplicate after verifying it is a stale developer build." >&2
                exit 1
            fi
        fi
    else
        rm -f "$apps_json"
    fi

    echo "==> Installing $bundle_id onto $dev_name"
    xcrun devicectl device install app --device "$ctl_id" "$app_path"
    echo "==> Launching $bundle_id on $dev_name"
    xcrun devicectl device process launch --device "$ctl_id" --terminate-existing "$bundle_id" || true
}

cmd_sim_screenshots() {
    local out_dir="${1:-$ROOT_DIR/out/ios-screenshots}"
    if use_satellites && [[ -z "${SIM_UDID:-}" && -z "${QUACK_IOS_SIMULATOR:-}" ]]; then
        exec satellites heavy-slot -- satellites job-sim run quack-screenshots -- "$ROOT_DIR/tools/ios-companion.sh" sim-screenshots "$out_dir"
    fi
    mkdir -p "$out_dir"
    cmd_build

    local sim_udid
    sim_udid="$(resolve_sim_udid)"
    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData")"
    local app_path="$derived_data/Build/Products/Debug-iphonesimulator/QuackCompanion.app"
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
    local derived_data
    derived_data="$(resolve_derived_data_dir "$BUILD_DIR/DerivedData-Archive")"
    local archive_args=("$@")
    run_heavy xcodebuild archive \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Release \
        -destination "generic/platform=iOS" \
        -derivedDataPath "$derived_data" \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -xcconfig "$LOCAL_SIGNING" \
        -allowProvisioningUpdates \
        ${archive_args[@]+"${archive_args[@]}"}
}

cmd_testflight() {
    if [[ ! -f "$LOCAL_SIGNING" ]]; then
        echo "error: missing $LOCAL_SIGNING" >&2
        echo "run: ./tools/ios-companion.sh setup-signing" >&2
        exit 1
    fi

    local bundle_id
    bundle_id="$(effective_bundle_id)"
    case "$bundle_id" in
        ""|org.projectquack.companion|com.example.*)
            echo "error: configure a unique bundle ID before uploading" >&2
            exit 1 ;;
    esac
    local team_id
    team_id="$(read_xcconfig_var "$LOCAL_SIGNING" "DEVELOPMENT_TEAM" || true)"
    if [[ -z "$team_id" || "$team_id" == YOUR_TEAM_ID ]]; then
        echo "error: configure DEVELOPMENT_TEAM before uploading" >&2
        exit 1
    fi
    prepare_asc_auth_args
    if [[ -n "$ASC_KEY_PATH$ASC_KEY_ID$ASC_ISSUER_ID" ]] &&
       [[ ! -f "$ASC_KEY_PATH" || ! -r "$ASC_KEY_PATH" || -z "$ASC_KEY_ID" || -z "$ASC_ISSUER_ID" ]]; then
        echo "error: complete ASC credentials and a readable ASC_KEY_PATH are required" >&2
        exit 1
    fi
    mkdir -p "$BUILD_DIR"
    if [[ -z "$ASC_TMP_DIR" ]]; then
        ASC_TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-asc.XXXXXX")"
    fi
    local export_plist="$ASC_TMP_DIR/ExportOptions.plist"
    python3 - "$IOS_DIR/Config/ExportOptions-TestFlight.plist" "$export_plist" "$team_id" <<'PY'
import os, plistlib, sys
with open(sys.argv[1], "rb") as source:
    options = plistlib.load(source)
options["teamID"] = sys.argv[3]
if os.environ.get("ASC_KEY_PATH"):
    options["manageAppVersionAndBuildNumber"] = False
with open(sys.argv[2], "wb") as output:
    plistlib.dump(options, output)
PY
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
        export_args=("${ASC_AUTH_ARGS[@]}")
    else
        echo "==> Archiving $bundle_id with local Xcode signing (set ASC_KEY_PATH/ASC_KEY_ID/ASC_ISSUER_ID for 1-command headless uploads)"
    fi

    cmd_archive ${archive_args[@]+"${archive_args[@]}"} 2>&1 | tee "$BUILD_DIR/testflight-archive.log"

    echo "==> Exporting & uploading to TestFlight"
    run_heavy xcodebuild -exportArchive \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -exportPath "$BUILD_DIR/TestFlightExport" \
        -exportOptionsPlist "$export_plist" \
        -allowProvisioningUpdates \
        ${export_args[@]+"${export_args[@]}"} 2>&1 | tee "$BUILD_DIR/testflight-export.log"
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
