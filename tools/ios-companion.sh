#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Reproducible local & CI helper for the native iOS Quack Companion app.
# Usage:
#   ./tools/ios-companion.sh gen              # Generate Xcode project via xcodegen
#   ./tools/ios-companion.sh test             # Run QuackKit swift test + iOS Simulator tests
#   ./tools/ios-companion.sh build            # Build iOS Simulator debug app
#   ./tools/ios-companion.sh sim-screenshots [out_dir]  # Capture demo screenshots on Simulator
#   ./tools/ios-companion.sh archive          # Archive Release .xcarchive (requires LocalSigning.xcconfig)
#   ./tools/ios-companion.sh testflight       # Export & upload archive to TestFlight via App Store Connect

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
IOS_DIR="$ROOT_DIR/ios/QuackCompanion"
PROJECT_FILE="$IOS_DIR/QuackCompanion.xcodeproj"
SCHEME="QuackCompanion"
SIM_NAME="${QUACK_IOS_SIMULATOR:-iPhone 17 Pro}"
BUILD_DIR="$IOS_DIR/build"

require_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required tool '$1' not found in PATH" >&2
        exit 1
    fi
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

cmd_gen() {
    require_cmd xcodegen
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
    if [[ ! -f "$IOS_DIR/Config/LocalSigning.xcconfig" ]]; then
        echo "error: missing $IOS_DIR/Config/LocalSigning.xcconfig" >&2
        echo "copy Config/LocalSigning.xcconfig.example -> Config/LocalSigning.xcconfig and set DEVELOPMENT_TEAM" >&2
        exit 1
    fi
    cmd_gen
    mkdir -p "$BUILD_DIR"
    xcodebuild archive \
        -project "$PROJECT_FILE" \
        -scheme "$SCHEME" \
        -configuration Release \
        -destination "generic/platform=iOS" \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -allowProvisioningUpdates
}

cmd_testflight() {
    cmd_archive
    local extra_args=()
    if [[ -n "${ASC_KEY_PATH:-}" && -n "${ASC_KEY_ID:-}" && -n "${ASC_ISSUER_ID:-}" ]]; then
        extra_args+=(
            -authenticationKeyPath "$ASC_KEY_PATH"
            -authenticationKeyID "$ASC_KEY_ID"
            -authenticationKeyIssuerID "$ASC_ISSUER_ID"
        )
    fi
    xcodebuild -exportArchive \
        -archivePath "$BUILD_DIR/QuackCompanion.xcarchive" \
        -exportPath "$BUILD_DIR/TestFlightExport" \
        -exportOptionsPlist "$IOS_DIR/Config/ExportOptions-TestFlight.plist" \
        -allowProvisioningUpdates \
        "${extra_args[@]}"
}

case "${1:-}" in
    gen) cmd_gen ;;
    test) cmd_test ;;
    build) cmd_build ;;
    sim-screenshots) shift; cmd_sim_screenshots "${1:-}" ;;
    archive) cmd_archive ;;
    testflight) cmd_testflight ;;
    *)
        echo "Usage: $0 {gen|test|build|sim-screenshots [out_dir]|archive|testflight}" >&2
        exit 2
        ;;
esac
