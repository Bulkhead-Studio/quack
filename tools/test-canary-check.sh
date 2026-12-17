#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Offline synthetic pass + negative-control verification suite for tools/quack-canary-check.sh.
# Strictly 0 dB silent, runs 100% locally via --local + QUACK_CANARY_ROOT and stubbed system tools.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-canary-test.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_contains() {
  local haystack="$1"
  local needle="$2"
  local label="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    fail "$label: expected output to contain '$needle', got:\n$haystack"
  fi
}

# Build synthetic root & stub toolchain
ROOT="$TMP_DIR/root"
STUB_BIN="$TMP_DIR/bin"
STATE_DIR="$TMP_DIR/state"
mkdir -p \
  "$STUB_BIN" \
  "$STATE_DIR" \
  "$ROOT/opt/quack" \
  "$ROOT/usr/local/bin" \
  "$ROOT/var/lib/quack/prompts" \
  "$ROOT/var/lib/quack/packs" \
  "$ROOT/etc/quack" \
  "$ROOT/usr/share/quack/wakewords/whisper-wake/presets" \
  "$ROOT/proc/4242/task/4242"

# Generate exact voice_rules.md matching crates/quack-agent/src/prompt.rs
python3 - "$REPO_ROOT/crates/quack-agent/src/prompt.rs" "$ROOT/var/lib/quack/prompts/voice_rules.md" <<'PY'
import ast, re, sys
from pathlib import Path
src = Path(sys.argv[1]).read_text(encoding="utf-8")
marker = 'pub const DEFAULT_VOICE_RULES_MD: &str = "'
start = src.index(marker) + len(marker) - 1
end = src.index('";\n', start) + 1
literal = re.sub(r'\\\n[ \t]*', '', src[start:end])
text = ast.literal_eval(literal)
Path(sys.argv[2]).write_text(text, encoding="utf-8")
PY

# Canonical quack.toml
cat > "$ROOT/etc/quack/quack.toml" <<'EOF'
version = 1
[quack]
enabled = true
EOF

# Stock Sound Packs sync stamp
printf '{"version":"v3.0"}\n' > "$ROOT/var/lib/quack/packs/.stock-packs-sync.json"

# WhisperWake pack + SHA256SUMS
printf 'onnx-stub' > "$ROOT/usr/share/quack/wakewords/whisper-wake/tiny-encoder.int8.onnx"
printf 'qwake-stub' > "$ROOT/usr/share/quack/wakewords/whisper-wake/presets/hey_quack.qwake"
printf 'qnb1-stub' > "$ROOT/usr/share/quack/wakewords/whisper-wake/neg_bank.qnb1"
(
  cd "$ROOT/usr/share/quack/wakewords/whisper-wake"
  sha256sum tiny-encoder.int8.onnx presets/hey_quack.qwake neg_bank.qnb1 > SHA256SUMS
)

# Stub binaries under /opt/quack and /usr/local/bin
cat > "$ROOT/opt/quack/quack" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "$ROOT/opt/quack/quack-video-player" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "$ROOT/opt/quack/quackctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
case "\${1:-}" in
  packs)
    printf '{"synced":true,"expected_version":"v3.0"}\n'
    ;;
  health)
    cat "$STATE_DIR/health.json"
    ;;
  *)
    echo "unexpected quackctl args: \$*" >&2
    exit 2
    ;;
esac
EOF
chmod +x "$ROOT/opt/quack/quack" "$ROOT/opt/quack/quack-video-player" "$ROOT/opt/quack/quackctl"
cp "$ROOT/opt/quack/quackctl" "$ROOT/usr/local/bin/quackctl"
chmod +x "$ROOT/usr/local/bin/quackctl"

# Stub ldd, getconf, systemctl, journalctl
cat > "$STUB_BIN/ldd" <<'EOF'
#!/usr/bin/env bash
echo "	libc.so.6 => /lib/aarch64-linux-gnu/libc.so.6 (0x0000ffff00000000)"
EOF

cat > "$STUB_BIN/getconf" <<EOF
#!/usr/bin/env bash
if [ "\${1:-}" = "CLK_TCK" ]; then
  if [ -r "$STATE_DIR/ui_next_stat" ]; then
    next_vals="\$(cat "$STATE_DIR/ui_next_stat")"
    rm -f "$STATE_DIR/ui_next_stat"
    (
      sleep 0.15
      read -r u s <<<"\$next_vals"
      printf '4242 (quack main (ui)) S 1 4242 4242 0 -1 4194304 100 0 0 0 %s %s 0 0 20 0 8 0 12345 100000 500\n' \
        "\$u" "\$s" > "$ROOT/proc/4242/task/4242/stat.tmp"
      mv -f "$ROOT/proc/4242/task/4242/stat.tmp" "$ROOT/proc/4242/task/4242/stat"
    ) </dev/null >/dev/null 2>&1 &
  fi
  echo "100"
  exit 0
fi
exec /usr/bin/getconf "\$@"
EOF

cat > "$STUB_BIN/systemctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
cmd="\${1:-}"
shift || true
case "\$cmd" in
  is-active)
    quiet=0
    if [ "\${1:-}" = "--quiet" ] || [ "\${1:-}" = "-q" ]; then
      quiet=1
      shift
    fi
    unit="\${1:-}"
    if [ "\$unit" = "mediamtx.service" ]; then
      if [ "\$(cat "$STATE_DIR/mediamtx_installed" 2>/dev/null || echo 1)" = "1" ]; then
        [ "\$quiet" = "1" ] || echo "active"
        exit 0
      fi
      [ "\$quiet" = "1" ] || echo "inactive"
      exit 3
    fi
    [ "\$quiet" = "1" ] || echo "active"
    ;;
  is-enabled)
    quiet=0
    if [ "\${1:-}" = "--quiet" ] || [ "\${1:-}" = "-q" ]; then
      quiet=1
      shift
    fi
    unit="\${1:-}"
    if [ "\$unit" = "mediamtx.service" ] && [ "\$(cat "$STATE_DIR/mediamtx_installed" 2>/dev/null || echo 1)" != "1" ]; then
      exit 1
    fi
    [ "\$quiet" = "1" ] || echo "enabled"
    ;;
  list-unit-files)
    unit="\${1:-}"
    if [ "\$unit" = "mediamtx.service" ] && [ "\$(cat "$STATE_DIR/mediamtx_installed" 2>/dev/null || echo 1)" = "1" ]; then
      echo "mediamtx.service enabled enabled"
    fi
    ;;
  show)
    prop=""
    while [ "\$#" -gt 0 ]; do
      case "\$1" in
        -p) prop="\$2"; shift 2 ;;
        --value) shift ;;
        *) shift ;;
      esac
    done
    case "\$prop" in
      NRestarts) echo "0" ;;
      InvocationID) echo "inv-canary-test-001" ;;
      MainPID) echo "4242" ;;
      *) echo "" ;;
    esac
    ;;
  *)
    exit 0
    ;;
esac
EOF

cat > "$STUB_BIN/journalctl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
unit=""
inv_match=""
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    -u) unit="\$2"; shift 2 ;;
    _SYSTEMD_INVOCATION_ID=*) inv_match="\${1#_SYSTEMD_INVOCATION_ID=}"; shift ;;
    *) shift ;;
  esac
done
if [ "\$unit" = "mediamtx.service" ]; then
  if [ -n "\$inv_match" ]; then
    echo "FAIL: mediamtx.service journal check must NOT filter by _SYSTEMD_INVOCATION_ID" >&2
    exit 9
  fi
  n="\$(cat "$STATE_DIR/mediamtx_lines" 2>/dev/null || echo 10)"
  if [ "\$n" -gt 0 ]; then
    seq 1 "\$n" | sed 's/^/mediamtx line /'
  fi
  exit 0
fi
cat <<'LOGS'
2026-12-10T08:00:00Z host quack[4242]: level=info event=audio_started
2026-12-10T08:00:01Z host quack[4242]: level=info wake slot hey_quack (whisper_wake tiny-encoder)
2026-12-10T08:00:01Z host quack[4242]: level=info event=wake_manager_started
LOGS
EOF
chmod +x "$STUB_BIN/ldd" "$STUB_BIN/getconf" "$STUB_BIN/systemctl" "$STUB_BIN/journalctl"

write_proc_stat() {
  local utime="$1"
  local stime="$2"
  # Intentionally include spaces & nested parens inside (comm) to test parser safety!
  printf '4242 (quack main (ui)) S 1 4242 4242 0 -1 4194304 100 0 0 0 %s %s 0 0 20 0 8 0 12345 100000 500\n' \
    "$utime" "$stime" > "$ROOT/proc/4242/task/4242/stat.tmp"
  mv -f "$ROOT/proc/4242/task/4242/stat.tmp" "$ROOT/proc/4242/task/4242/stat"
}

write_clean_health() {
  cat > "$STATE_DIR/health.json" <<'EOF'
{
  "schema_version": 1,
  "status": "pass",
  "ok": true,
  "total_turns": 6,
  "self_echo_count": 0,
  "pcm24k_zero_dropout_count": 0,
  "wake_eval_duty_p95_pct": 11.4,
  "wake_total_cpu_p95_pct": 18.2,
  "wedged_resume_without_transcript_count": 0,
  "audible_empty_said_reply_count": 0,
  "pre_post_duplicate_audio_turns": 0,
  "duplicate_same_turn_tool_count": 0,
  "sub2s_local_vad_barge_in_count": 2,
  "query_pre_post_speech_turns": 0,
  "aec_active_turns": 4,
  "aec_active_missing_erle_turns": 0,
  "aec_erle_p50_db": 14.6,
  "aec_erle_sample_count": 4,
  "hard_violations": []
}
EOF
}

reset_clean_state() {
  cp "$ROOT/opt/quack/quackctl" "$ROOT/usr/local/bin/quackctl"
  chmod +x "$ROOT/usr/local/bin/quackctl"
  rm -f "$STATE_DIR/ui_next_stat"
  write_proc_stat 1000 200
  echo "1" > "$STATE_DIR/mediamtx_installed"
  echo "120" > "$STATE_DIR/mediamtx_lines"
  rm -f "$ROOT/var/lib/quack/packs.db-wal" "$ROOT/var/lib/quack/packs/packs.db-wal"
  python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"w" * 1024)' \
    "$ROOT/var/lib/quack/packs.db-wal"
  write_clean_health
}

run_canary() {
  PATH="$STUB_BIN:$PATH" \
  QUACK_CANARY_ROOT="$ROOT" \
  QUACK_CANARY_UI_SAMPLE_SECS="${TEST_UI_SAMPLE_SECS:-0.05}" \
    bash "$REPO_ROOT/tools/quack-canary-check.sh" --local "$@"
}

# ---- 1. Clean baseline pass (with --soak, active playback + ERLE samples, 120 mediamtx lines, <2MiB WAL) ----
reset_clean_state
out="$(run_canary --soak 2>&1)" || fail "clean baseline canary unexpectedly failed:\n$out"
assert_contains "$out" "quackctl parity:" "baseline should log quackctl parity"
assert_contains "$out" "main-UI thread CPU:" "baseline should log main-UI thread CPU"
assert_contains "$out" "mediamtx.service 1h journal lines: 120" "baseline should log mediamtx line count"
assert_contains "$out" "packs.db-wal (" "baseline should log packs.db-wal path"
assert_contains "$out" "1024 bytes" "baseline should log packs.db-wal size"
assert_contains "$out" "aec_erle_p50_db=14.6dB" "baseline should surface aec_erle_p50_db"
assert_contains "$out" "aec_erle_sample_count=4" "baseline should surface aec_erle_sample_count"
echo "PASS: clean baseline canary (all 5 checks + active-playback ERLE)"

for channel in audible_empty_said_reply_count pre_post_duplicate_audio_turns duplicate_same_turn_tool_count sub2s_local_vad_barge_in_count; do
  for mutation in missing negative fractional boolean conflicting oversized; do
    reset_clean_state
    python3 - "$STATE_DIR/health.json" "$channel" "$mutation" <<'PY'
import json, sys
from pathlib import Path
path = Path(sys.argv[1])
data = json.loads(path.read_text())
key, mutation = sys.argv[2:]
if mutation == "missing":
    del data[key]
elif mutation == "conflicting":
    data["counters"] = {key: data[key] + 1}
else:
    data[key] = {"negative": -1, "fractional": 0.5, "boolean": False, "oversized": 10**400}[mutation]
path.write_text(json.dumps(data))
PY
    rc=0
    out="$(run_canary --soak 2>&1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "strict soak accepted $mutation $channel"
    assert_contains "$out" "$channel" "strict soak should name invalid channel"
  done
done
reset_clean_state
python3 - "$STATE_DIR/health.json" <<'PY'
import json, sys
from pathlib import Path
path = Path(sys.argv[1])
data = json.loads(path.read_text())
data["audible_empty_said_reply_count"] = False
data["audible_empty_said_reply"] = 0
path.write_text(json.dumps(data))
PY
rc=0
out="$(run_canary --soak 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "strict soak let a valid alias hide a malformed count"
assert_contains "$out" "audible_empty_said_reply_count" "strict soak should name malformed channel"
echo "PASS: all four health channels require consistent unsigned counts"

for mutation in duplicate oversized_wire fractional_wire; do
  reset_clean_state
  python3 - "$STATE_DIR/health.json" "$mutation" <<'PY'
import sys
from pathlib import Path
path = Path(sys.argv[1])
token = {
    "duplicate": '1, "audible_empty_said_reply_count": 0',
    "oversized_wire": "9" * 4401,
    "fractional_wire": "1e-400",
}[sys.argv[2]]
path.write_text(path.read_text().replace('"audible_empty_said_reply_count": 0', f'"audible_empty_said_reply_count": {token}'))
PY
  rc=0
  out="$(run_canary --soak 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "strict soak accepted $mutation health JSON"
  if [ "$mutation" = "fractional_wire" ]; then
    assert_contains "$out" "audible_empty_said_reply_count" "fractional count should name the invalid channel"
  else
    assert_contains "$out" "invalid soak health JSON" "bad JSON should produce a gate failure"
  fi
done
echo "PASS: duplicate keys, oversized JSON integers, and subnormal fractional counts rejected"

for token in 1e-400 "$(printf '%0401d' 1 | tr 0 9)"; do
  reset_clean_state
  python3 - "$STATE_DIR/health.json" "$token" <<'PY'
import sys
from pathlib import Path
path = Path(sys.argv[1])
path.write_text(path.read_text().replace('"self_echo_count": 0', f'"self_echo_count": {sys.argv[2]}'))
PY
  rc=0
  out="$(run_canary --soak 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "strict soak accepted invalid self_echo_count"
  assert_contains "$out" "self_echo_count missing, invalid, or conflicting count" "strict soak should name invalid echo count"
done

# ---- 1b. Fresh-boot 0-turn soak pass + mediamtx absent + packs.db-wal absent ----
reset_clean_state
echo "0" > "$STATE_DIR/mediamtx_installed"
rm -f "$ROOT/var/lib/quack/packs.db-wal" "$ROOT/var/lib/quack/packs/packs.db-wal"
cat > "$STATE_DIR/health.json" <<'EOF'
{
  "schema_version": 1,
  "status": "pass",
  "ok": true,
  "total_turns": 0,
  "self_echo_count": 0,
  "pcm24k_zero_dropout_count": 0,
  "wake_eval_duty_p95_pct": 9.0,
  "wedged_resume_without_transcript_count": 0,
  "audible_empty_said_reply_count": 0,
  "pre_post_duplicate_audio_turns": 0,
  "duplicate_same_turn_tool_count": 0,
  "sub2s_local_vad_barge_in_count": 0,
  "aec_active_turns": 0,
  "aec_erle_sample_count": 0,
  "hard_violations": []
}
EOF
out="$(run_canary --soak 2>&1)" || fail "fresh-boot 0-turn canary unexpectedly failed:\n$out"
assert_contains "$out" "mediamtx.service: not installed" "absent mediamtx should skip cleanly"
assert_contains "$out" "packs.db-wal: absent" "absent WAL should pass cleanly"
assert_contains "$out" "observations=0 turns (unobserved)" "0-turn soak must explicitly distinguish zero observations"
# Also check omitted wake_eval_duty_p95_pct reports n/a (unobserved) rather than 0.0%.
python3 - "$STATE_DIR/health.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d.pop("wake_eval_duty_p95_pct", None)
p.write_text(json.dumps(d))
PY
out_no_wd="$(run_canary --soak 2>&1)" || fail "fresh-boot absent wake duty canary failed:\n$out_no_wd"
assert_contains "$out_no_wd" "wake_eval_duty_p95_pct=n/a (unobserved)" "absent wake duty must not report 0.0%"
echo "PASS: fresh-boot 0-turn soak, absent mediamtx, absent packs.db-wal"

# ---- 2. Negative control (a): quackctl sha256 parity mismatch ----
reset_clean_state
printf '\n# stale drift\n' >> "$ROOT/usr/local/bin/quackctl"
rc=0
out="$(run_canary 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "check (a) failed to reject quackctl sha256 mismatch"
assert_contains "$out" "quackctl sha256 mismatch" "check (a) error message"
echo "PASS: negctrl (a) quackctl sha256 mismatch rejected"

# ---- 3. Negative control (b): idle main-UI thread CPU > 15% ----
reset_clean_state
write_proc_stat 1000 200
# Advance utime by 18 ticks (0.18s CPU) during a 0.4s sample -> ~45% CPU > 15%
echo "1018 200" > "$STATE_DIR/ui_next_stat"
rc=0
out="$(TEST_UI_SAMPLE_SECS=0.4 run_canary 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "check (b) failed to reject ~45% idle main-UI thread CPU:\n$out"
assert_contains "$out" "main-UI thread CPU" "check (b) error message"

# Positive control (b): 2 ticks (0.02s) over 0.4s -> ~5% CPU <= 15% passes
reset_clean_state
write_proc_stat 1000 200
echo "1002 200" > "$STATE_DIR/ui_next_stat"
out="$(TEST_UI_SAMPLE_SECS=0.4 run_canary 2>&1)" || fail "check (b) rejected ~5% CPU:\n$out"
assert_contains "$out" "main-UI thread CPU:" "check (b) positive control output"
echo "PASS: negctrl (b) idle main-UI thread CPU ceiling (45% rejected, 5% passed)"

# ---- 4. Negative control (c): mediamtx.service 1h journal lines > 120 ----
reset_clean_state
echo "121" > "$STATE_DIR/mediamtx_lines"
rc=0
out="$(run_canary 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "check (c) failed to reject 121 mediamtx journal lines"
assert_contains "$out" "mediamtx.service logged 121 lines" "check (c) error message"
echo "PASS: negctrl (c) mediamtx 1h journal rate > 120 rejected"

# ---- 5. Negative control (d): packs.db-wal >= 2 MiB (2097152 bytes) at production state_dir path ----
reset_clean_state
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"\0" * 2097152)' \
  "$ROOT/var/lib/quack/packs.db-wal"
rc=0
out="$(run_canary 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "check (d) failed to reject 2 MiB /var/lib/quack/packs.db-wal"
assert_contains "$out" "2097152" "check (d) error message"

# Boundary positive control: 2097151 bytes (< 2 MiB) must pass
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"\0" * 2097151)' \
  "$ROOT/var/lib/quack/packs.db-wal"
out="$(run_canary 2>&1)" || fail "check (d) rejected 2097151-byte packs.db-wal:\n$out"

# Custom TOML test: single-quoted relative `state_dir` + trailing comment on `[paths]` must be parsed via tomllib.
cp "$ROOT/etc/quack/quack.toml" "$STATE_DIR/quack.toml.bak"
mkdir -p "$ROOT/etc/quack/custom-state"
cat > "$ROOT/etc/quack/quack.toml" <<'TOML'
[paths] # trailing comment
state_dir = 'custom-state' # single-quoted relative path
TOML
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"\0" * 2097152)' \
  "$ROOT/etc/quack/custom-state/packs.db-wal"
rc=0
out="$(run_canary 2>&1)" || rc=$?
mv -f "$STATE_DIR/quack.toml.bak" "$ROOT/etc/quack/quack.toml"
rm -rf "$ROOT/etc/quack/custom-state"
[ "$rc" -ne 0 ] || fail "check (d) failed to parse single-quoted relative state_dir with trailing TOML comment"
assert_contains "$out" "2097152" "check (d) custom TOML error message"

# Trailing-space state_dir and symlink + `..` traversal must both resolve via OS filesystem, not normpath/strip.
cp "$ROOT/etc/quack/quack.toml" "$STATE_DIR/quack.toml.bak"
mkdir -p "$ROOT/etc/quack/spaced-dir "
cat > "$ROOT/etc/quack/quack.toml" <<'TOML'
[paths]
state_dir = 'spaced-dir '
TOML
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"\0" * 2097152)' \
  "$ROOT/etc/quack/spaced-dir /packs.db-wal"
rc=0
out="$(run_canary 2>&1)" || rc=$?
rm -rf "$ROOT/etc/quack/spaced-dir "
[ "$rc" -ne 0 ] || fail "check (d) failed to preserve trailing space in state_dir"

mkdir -p "$ROOT/var/lib/alt-parent/leaf"
ln -s "$ROOT/var/lib/alt-parent/leaf" "$ROOT/etc/quack/link-to-leaf"
cat > "$ROOT/etc/quack/quack.toml" <<'TOML'
[paths]
state_dir = 'link-to-leaf/..'
TOML
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"\0" * 2097152)' \
  "$ROOT/var/lib/alt-parent/packs.db-wal"
rc=0
out="$(run_canary 2>&1)" || rc=$?
mv -f "$STATE_DIR/quack.toml.bak" "$ROOT/etc/quack/quack.toml"
rm -rf "$ROOT/etc/quack/link-to-leaf" "$ROOT/var/lib/alt-parent"
[ "$rc" -ne 0 ] || fail "check (d) failed to resolve symlink + .. state_dir via filesystem"
echo "PASS: negctrl (d) packs.db-wal 2 MiB ceiling at /var/lib/quack/packs.db-wal + custom/spaced/symlink TOML"

# ---- 6. Negative controls (e): 4+1 double-response counters, wake_total_cpu_p95_pct, aec_erle_db ----
inject_health_and_expect_fail() {
  local label="$1"
  local patch_py="$2"
  local expected_needle="$3"
  reset_clean_state
  python3 - "$STATE_DIR/health.json" "$patch_py" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
data = json.loads(p.read_text(encoding="utf-8"))
patch = json.loads(sys.argv[2])
for k, v in patch.items():
    if v is None:
        data.pop(k, None)
    else:
        data[k] = v
p.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
  local rc=0
  local out
  out="$(run_canary --soak 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "check (e) $label failed to reject injected violation:\n$out"
  assert_contains "$out" "$expected_needle" "check (e) $label"
}

inject_health_and_expect_fail "audible_empty_said_reply_count=1" \
  '{"audible_empty_said_reply_count": 1}' "audible_empty_said_reply_count"
inject_health_and_expect_fail "pre_post_duplicate_audio_turns=1" \
  '{"pre_post_duplicate_audio_turns": 1}' "pre_post_duplicate_audio_turns"
inject_health_and_expect_fail "duplicate_same_turn_tool_count=1" \
  '{"duplicate_same_turn_tool_count": 1}' "duplicate_same_turn_tool_count"
inject_health_and_expect_fail "sub2s_local_vad_barge_in_count=3" \
  '{"sub2s_local_vad_barge_in_count": 3}' "sub2s_local_vad_barge_in_count"
# `query_pre_post_speech_turns` aligns with `health.rs` as warning/telemetry (must surface cleanly without false hard-fail).
reset_clean_state
python3 - "$STATE_DIR/health.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text(encoding="utf-8"))
d["query_pre_post_speech_turns"] = 1
p.write_text(json.dumps(d, indent=2) + "\n", encoding="utf-8")
PY
out="$(run_canary --soak 2>&1)" || fail "check (e) query_pre_post_speech_turns=1 should warn/report cleanly, not hard-fail:\n$out"
assert_contains "$out" "query_pre_post=1" "check (e) query_pre_post_speech_turns surfaced"
inject_health_and_expect_fail "wake_total_cpu_p95_pct=25.5" \
  '{"wake_total_cpu_p95_pct": 25.5}' "wake_total_cpu_p95_pct"
inject_health_and_expect_fail "aec_erle_sample_count=0 with active playback turns" \
  '{"aec_active_turns": 4, "aec_active_missing_erle_turns": 0, "aec_erle_sample_count": 0, "aec_erle_p50_db": null}' "aec_erle_sample_count=0"
inject_health_and_expect_fail "active playback turn missing ERLE even when inactive turn has ERLE" \
  '{"aec_active_turns": 2, "aec_active_missing_erle_turns": 1, "aec_erle_sample_count": 1, "aec_erle_p50_db": 15.0}' "aec_active_missing_erle_turns=1"
inject_health_and_expect_fail "aec_active counter true with 0 ERLE samples" \
  '{"aec_active_turns": null, "counters": {"aec_active": true}, "aec_erle_sample_count": 0, "aec_erle_p50_db": null}' "aec_erle_sample_count=0"

echo "PASS: negctrl (e) all 8 health/AEC/CPU violations rejected"

# A pooled percentile can hide a sustained wake burst on one release.
reset_clean_state
python3 - "$STATE_DIR/health.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["wake_eval_duty_p95_pct"] = 8.64
d["by_git_sha"] = {
    "abcd11112222": dict(d, git_sha="abcd11112222", wake_eval_duty_p95_pct=2.83),
    "abcd11113333": dict(d, git_sha="abcd11113333", wake_eval_duty_p95_pct=53.23,
                         wake_total_cpu_p95_pct=46.20, status="fail",
                         hard_violations=[dict(code="wake_eval_duty_high", count=3)]),
    "cdef00001111": dict(d, git_sha="cdef00001111", wake_total_cpu_p95_pct=26.0),
}
p.write_text(json.dumps(d))
PY
out="$(run_canary --soak 2>&1)" || fail "unexpected aggregate failure"
assert_contains "$out" "wake_eval_duty_p95_pct=8.6%" "pooled wake duty"
assert_contains "$out" "--sha" "pooled health must flag a failed build"
out="$(run_canary --soak --sha abcd11112222 2>&1)" || fail "retired build blocked healthy build"
assert_contains "$out" "wake_eval_duty_p95_pct=2.8%" "installed wake duty"
for sha in abcd11113333 ABCD111133330000000000000000000000000000; do
  if out="$(run_canary --soak --sha "$sha" 2>&1)"; then fail "missed installed wake failure"; fi
  assert_contains "$out" "wake_eval_duty_high" "installed hard violation"
done
if out="$(run_canary --soak --sha cdef00001111 2>&1)"; then fail "missed installed CPU limit"; fi
assert_contains "$out" "wake_total_cpu_p95_pct=26.0" "installed CPU limit"
out="$(run_canary --soak --sha 9999eeee7777 2>&1)" || fail "fresh boot failed"
assert_contains "$out" "9999eeee7777: unobserved" "fresh build without telemetry"
python3 - "$STATE_DIR/health.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["self_echo_count"] = 1
p.write_text(json.dumps(d))
PY
if out="$(run_canary --soak --sha abcd11112222 2>&1)"; then fail "installed build hid aggregate failure"; fi
assert_contains "$out" "self_echo=1" "aggregate check preserved"
for sha in '' abcd1111 "abcd1111222'" 'abcd1111222;' 'abcd1111222 ' abcd111122223; do
  rc=0
  run_canary --soak --sha "$sha" >/dev/null 2>&1 || rc=$?
  [ "$rc" -eq 2 ] || fail "invalid revision accepted"
done
echo "PASS: mixed-build soak, full and short revisions, fresh boot and aggregate failures"
echo "ALL CANARY CHECK TESTS PASSED"
