#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Strictly 0 dB silent post-deploy health & parity check for a ThinkSmart host.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/.."

TARGET=""
EXPECT_WEB=0
RUN_SOAK=0
LOCAL_MODE=0
SELF_TEST=0
SINCE="24h"
SOAK_SHA=""
SSH_KEY="${HOME}/.ssh/id_ed25519"
UI_SAMPLE_SECS="${QUACK_CANARY_UI_SAMPLE_SECS:-5}"

usage() {
  echo "Usage: $0 <user@host> [--expect-web] [--soak [--sha REV]] [--since 24h] [--ssh-key path]"
  echo "       $0 --local [--expect-web] [--soak [--sha REV]] [--since 24h]"
  echo "       --sha checks the installed build (12 or 40 hex digits) alongside the full window"
  echo "       $0 --self-test"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --expect-web)
      EXPECT_WEB=1
      shift
      ;;
    --soak)
      RUN_SOAK=1
      shift
      ;;
    --local)
      LOCAL_MODE=1
      shift
      ;;
    --self-test)
      SELF_TEST=1
      shift
      ;;
    --since)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      SINCE="$2"
      shift 2
      ;;
    --sha)
      if [[ -n "$SOAK_SHA" || ! "${2:-}" =~ ^([0-9a-fA-F]{12}|[0-9a-fA-F]{40})$ ]]; then
        usage >&2
        exit 2
      fi
      SOAK_SHA="$2"
      shift 2
      ;;
    --ssh-key)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      SSH_KEY="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "Unknown flag: $1" >&2
      exit 2
      ;;
    *)
      [ -z "$TARGET" ] || { echo "Unexpected extra argument: $1" >&2; exit 2; }
      TARGET="$1"
      shift
      ;;
  esac
done

if [[ -n "$SOAK_SHA" && "$RUN_SOAK" != 1 ]]; then
  usage >&2
  exit 2
fi

if [ "$SELF_TEST" = "1" ]; then
  exec bash "$SCRIPT_DIR/test-canary-check.sh"
fi

if [ "$LOCAL_MODE" = "0" ]; then
  [ -n "$TARGET" ] || { usage >&2; exit 2; }
fi

case "$SINCE" in
  ''|*[!0-9a-zA-Z]*)
    echo "Invalid --since window: $SINCE (expected e.g. 24h, 6h, 7d)" >&2
    exit 2
    ;;
esac

if ! [[ "$UI_SAMPLE_SECS" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
  echo "Invalid QUACK_CANARY_UI_SAMPLE_SECS: $UI_SAMPLE_SECS" >&2
  exit 2
fi

EXPECTED_SHA=$(python3 - <<'PY'
import ast, hashlib, re
from pathlib import Path

src = Path("crates/quack-agent/src/prompt.rs").read_text(encoding="utf-8")
marker = 'pub const DEFAULT_VOICE_RULES_MD: &str = "'
start = src.index(marker) + len(marker) - 1
end = src.index('";\n', start) + 1
literal = re.sub(r'\\\n[ \t]*', '', src[start:end])
text = ast.literal_eval(literal)
print(hashlib.sha256(text.encode("utf-8")).hexdigest())
PY
)

emit_check_script() {
  cat <<'REMOTE'
set -euo pipefail

check_unit() {
  local unit="$1"
  local state restarts
  state="$(systemctl is-active "$unit" || true)"
  restarts="$(systemctl show -p NRestarts --value "$unit")"
  echo "  $unit: state=$state NRestarts=$restarts"
  [ "$state" = "active" ] || { echo "FAIL: $unit not active ($state)" >&2; return 1; }
  [ "$restarts" = "0" ] || { echo "FAIL: $unit restarted (NRestarts=$restarts)" >&2; return 1; }
}

echo "=== Canary Check (${HOSTNAME:-$(hostname)}) ==="
check_unit quack.service
if [ "$EXPECT_WEB" = "1" ]; then
  check_unit quack-web.service
fi

for bin in "${ROOT}/opt/quack/quack" "${ROOT}/opt/quack/quackctl" "${ROOT}/opt/quack/quack-video-player"; do
  [ -x "$bin" ] || { echo "FAIL: missing or non-executable $bin" >&2; exit 1; }
  if ! ldd_out="$(ldd "$bin" 2>&1)" || [[ "$ldd_out" == *"not found"* ]]; then
    echo "FAIL: dynamic link check failed for $bin: $ldd_out" >&2
    exit 1
  fi
done
echo "  ldd: clean"

# (a) quackctl binary parity between /opt/quack/quackctl and /usr/local/bin/quackctl
if [ -e "${ROOT}/usr/local/bin/quackctl" ] || [ -L "${ROOT}/usr/local/bin/quackctl" ]; then
  if [ ! -r "${ROOT}/usr/local/bin/quackctl" ]; then
    echo "FAIL: /usr/local/bin/quackctl exists (or is a broken symlink) but is not readable" >&2
    exit 1
  fi
  opt_qc_sha="$(sha256sum "${ROOT}/opt/quack/quackctl" | awk '{print $1}')"
  usr_qc_sha="$(sha256sum "${ROOT}/usr/local/bin/quackctl" | awk '{print $1}')"
  if [ "$opt_qc_sha" != "$usr_qc_sha" ]; then
    echo "FAIL: quackctl sha256 mismatch (/opt/quack/quackctl=$opt_qc_sha vs /usr/local/bin/quackctl=$usr_qc_sha)" >&2
    exit 1
  fi
  echo "  quackctl parity: sha256=$opt_qc_sha (matches /usr/local/bin/quackctl)"
fi

# Operators run `quackctl` from PATH (/usr/local/bin) first; check the same binary they use.
QUACKCTL="${ROOT}/opt/quack/quackctl"
if [ -x "${ROOT}/usr/local/bin/quackctl" ]; then
  QUACKCTL="${ROOT}/usr/local/bin/quackctl"
fi
qc_rc=0
qc_probe="$("$QUACKCTL" health --since 1h --json 2>&1)" || qc_rc=$?
if [ "$qc_rc" -ne 0 ] && grep -Fq "unknown subcommand" <<<"$qc_probe"; then
  echo "FAIL: $QUACKCTL lacks the \`health\` subcommand (stale quackctl; reinstall to match /opt/quack)" >&2
  exit 1
fi
echo "  quackctl: $QUACKCTL (health available)"

# (b) Idle main-UI thread 5s CPU ceiling (<= 15%)
main_pid="$(systemctl show -p MainPID --value quack.service)"
if ! [[ "$main_pid" =~ ^[0-9]+$ ]] || [ "$main_pid" -le 0 ]; then
  echo "FAIL: invalid MainPID for quack.service: '$main_pid'" >&2
  exit 1
fi
clk_tck="$(getconf CLK_TCK)"
stat_path="${ROOT}/proc/${main_pid}/task/${main_pid}/stat"
python3 - "$stat_path" "$clk_tck" "$UI_SAMPLE_SECS" "$main_pid" <<'PY'
import sys, time
from pathlib import Path

stat_path = Path(sys.argv[1])
clk_tck = float(sys.argv[2])
sample_secs = float(sys.argv[3])
main_pid = sys.argv[4]

if clk_tck <= 0 or sample_secs <= 0:
    print(f"FAIL: invalid CLK_TCK={clk_tck} or sample_secs={sample_secs}", file=sys.stderr)
    sys.exit(1)

def read_ticks() -> int:
    raw = stat_path.read_text(encoding="utf-8")
    # Field 2 (comm) can contain spaces/parentheses; split strictly after the last ')'.
    rparen = raw.rfind(")")
    if rparen < 0:
        raise ValueError(f"malformed stat line in {stat_path}")
    fields = raw[rparen + 1 :].split()
    if len(fields) < 13:
        raise ValueError(f"too few stat fields ({len(fields)}) in {stat_path}")
    # fields[0] = field 3 (state); fields[11] = field 14 (utime); fields[12] = field 15 (stime).
    return int(fields[11]) + int(fields[12])

try:
    t0 = time.monotonic()
    ticks0 = read_ticks()
    time.sleep(sample_secs)
    t1 = time.monotonic()
    ticks1 = read_ticks()
except (OSError, ValueError) as exc:
    print(f"FAIL: unable to sample main-UI thread CPU from {stat_path}: {exc}", file=sys.stderr)
    sys.exit(1)

dt = max(t1 - t0, 1e-6)
d_ticks = max(0, ticks1 - ticks0)
cpu_pct = (d_ticks / clk_tck) / dt * 100.0
if cpu_pct > 15.0:
    print(
        f"FAIL: idle main-UI thread CPU={cpu_pct:.1f}% exceeds 15.0% ceiling "
        f"(pid={main_pid}, d_ticks={d_ticks}, clk_tck={clk_tck:.0f}, dt={dt:.2f}s)",
        file=sys.stderr,
    )
    sys.exit(1)
print(f"  main-UI thread CPU: {cpu_pct:.1f}% (pid={main_pid}, limit <= 15.0% over {dt:.2f}s)")
PY

# (c) mediamtx.service 1h journal rate ceiling (<= 120 lines across ALL invocations in window)
mediamtx_present=0
if systemctl is-active --quiet mediamtx.service 2>/dev/null \
    || systemctl is-enabled --quiet mediamtx.service 2>/dev/null \
    || systemctl list-unit-files mediamtx.service 2>/dev/null | grep -qw 'mediamtx\.service'; then
  mediamtx_present=1
fi
if [ "$mediamtx_present" = "1" ]; then
  mtx_since="${QUACK_CANARY_MEDIAMTX_SINCE:-1 hour ago}"
  mtx_lines="$(journalctl -q -u mediamtx.service --since "$mtx_since" -o cat --no-pager 2>/dev/null | wc -l | tr -d '[:space:]')"
  mtx_lines="${mtx_lines:-0}"
  echo "  mediamtx.service 1h journal lines: $mtx_lines (limit <= 120)"
  if [ "$mtx_lines" -gt 120 ]; then
    echo "FAIL: mediamtx.service logged $mtx_lines lines in window '$mtx_since' (limit <= 120; check privacy-shutter storm)" >&2
    exit 1
  fi
else
  echo "  mediamtx.service: not installed (skipped)"
fi

actual_sha="$(sha256sum "${ROOT}/var/lib/quack/prompts/voice_rules.md" | awk '{print $1}')"
echo "  voice_rules.md sha256: $actual_sha"
[ "$actual_sha" = "$EXPECTED_SHA" ] || {
  echo "FAIL: voice_rules.md sha256=$actual_sha expected=$EXPECTED_SHA" >&2
  exit 1
}

if grep -nE '^\s*(dir|state_dir|locales_dir|characters_dir|packs_dir)\s*=\s*"/(var/lib|opt)/home-companion' "${ROOT}/etc/quack/quack.toml" >/dev/null 2>&1; then
  echo "FAIL: legacy home-companion path remains in /etc/quack/quack.toml" >&2
  exit 1
fi
echo "  config paths: canonical"

if [ -e "${ROOT}/var/lib/quack/ha-auth.lock" ]; then
  owner_mode="$(stat -c '%U:%G:%a' "${ROOT}/var/lib/quack/ha-auth.lock")"
  echo "  ha-auth.lock: $owner_mode"
  [ "$owner_mode" = "quack:quack:600" ] || {
    echo "FAIL: ha-auth.lock ownership/mode expected quack:quack:600, got $owner_mode" >&2
    exit 1
  }
fi

inv_id="$(systemctl show -p InvocationID --value quack.service)"
[ -n "$inv_id" ] || { echo "FAIL: empty InvocationID for quack.service" >&2; exit 1; }
logs="$(journalctl -u quack.service _SYSTEMD_INVOCATION_ID="$inv_id" --no-pager)"
grep -qw "event=audio_started" <<<"$logs" || {
  echo "FAIL: missing event=audio_started for invocation $inv_id" >&2
  exit 1
}
if grep -Fq "ha-auth.json: Permission denied (os error 13)" <<<"$logs"; then
  echo "FAIL: HA lock Permission denied logged for invocation $inv_id" >&2
  exit 1
fi
echo "  journal audio_started + HA permissions: clean"

pack_dir="${ROOT}/usr/share/quack/wakewords/whisper-wake"
if [ ! -f "$pack_dir/tiny-encoder.int8.onnx" ] || [ ! -s "$pack_dir/presets/hey_quack.qwake" ] || [ ! -s "$pack_dir/neg_bank.qnb1" ]; then
  echo "FAIL: WhisperWake pack missing or incomplete under $pack_dir" >&2
  exit 1
fi
if ! (cd "$pack_dir" && sha256sum -c SHA256SUMS >/dev/null 2>&1); then
  echo "FAIL: WhisperWake pack SHA256SUMS verification failed under $pack_dir" >&2
  exit 1
fi
if grep -Eq 'wake slot hey_quack \((open_vocab|OpenVocab|micro_wake_word|mww)' <<<"$logs" ||
   grep -Fq "hey_quack.tflite" <<<"$logs" ||
   grep -Fq "falling back to microWakeWord" <<<"$logs"; then
  echo "FAIL: hey_quack fell back to legacy MWW primary-wake or OpenVocab engine for invocation $inv_id" >&2
  exit 1
fi
if grep -Fq "neural wake pack unavailable" <<<"$logs"; then
  echo "FAIL: neural wake pack unavailable fallback logged for invocation $inv_id" >&2
  exit 1
fi
if ! grep -Eq ' level=info .*wake slot hey_quack \(whisper_wake ' <<<"$logs" ||
   ! grep -Eq ' level=info .*event=wake_manager_started([[:space:]]|$)' <<<"$logs"; then
  echo "FAIL: missing loaded hey_quack WhisperWake slot or wake manager start in invocation $inv_id" >&2
  exit 1
fi
echo "  wake engine: WhisperWake active (pack SHA256SUMS ok, zero MWW primary-wake or OpenVocab fallback)"

packs="${ROOT}/var/lib/quack/packs"
if ! python3 -c 'import json, sys; sys.exit(json.load(open(sys.argv[1]))["version"] != "v3.0")' \
    "$packs/.stock-packs-sync.json"; then
  echo "FAIL: missing or invalid v3.0 stock Sound Packs stamp under $packs" >&2
  exit 1
fi
if ! "$QUACKCTL" packs status --packs-dir "$packs" --json |
    python3 -c 'import json, sys; s = json.load(sys.stdin); sys.exit(s.get("synced") is not True or s.get("expected_version") != "v3.0")'; then
  echo "FAIL: stock Sound Packs must report synced=true and expected_version=v3.0" >&2
  exit 1
fi
echo "  stock Sound Packs: synced v3.0"

# (d) packs.db-wal size ceiling (< 2 MiB = 2097152 bytes)
# Runtime opens `packs.db` directly under `state_dir` (default `/var/lib/quack/packs.db-wal`).
# Parse TOML directly and let OS path traversal resolve symlinks + `..` and preserve exact strings.
python3 - "${ROOT}" "$packs" <<'PY'
import os, sys, tomllib
from pathlib import Path

root_arg = sys.argv[1]
packs_dir = Path(sys.argv[2])
cfg_path = Path(f"{root_arg}/etc/quack/quack.toml") if root_arg else Path("/etc/quack/quack.toml")

raw_state_dir = None
if cfg_path.is_file():
    try:
        data = tomllib.loads(cfg_path.read_text(encoding="utf-8", errors="replace"))
        paths = data.get("paths")
        val = paths.get("state_dir") if isinstance(paths, dict) else None
        if isinstance(val, str) and val != "":
            raw_state_dir = val
    except Exception:
        raw_state_dir = None

if raw_state_dir is None:
    state_base = Path(f"{root_arg}/var/lib/quack") if root_arg else Path("/var/lib/quack")
elif os.path.isabs(raw_state_dir):
    state_base = Path(f"{root_arg}{raw_state_dir}") if root_arg else Path(raw_state_dir)
else:
    cfg_dir = Path(f"{root_arg}/etc/quack") if root_arg else Path("/etc/quack")
    state_base = cfg_dir / raw_state_dir

candidates = [state_base / "packs.db-wal", packs_dir / "packs.db-wal"]
seen_real: set[str] = set()
checked = 0
for wal in candidates:
    if not wal.exists():
        continue
    real_key = os.path.realpath(str(wal))
    if real_key in seen_real:
        continue
    seen_real.add(real_key)
    checked += 1
    wal_bytes = wal.stat().st_size
    print(f"  packs.db-wal ({wal}): {wal_bytes} bytes (limit < 2097152)")
    if wal_bytes >= 2097152:
        print(f"FAIL: {wal} size={wal_bytes} bytes >= 2097152 (2 MiB ceiling)", file=sys.stderr)
        sys.exit(1)

if checked == 0:
    print("  packs.db-wal: absent (clean)")
PY

# (e) Strict 4-channel health, wake_total_cpu_p95_pct, and aec_erle_db telemetry check
if [ "$RUN_SOAK" = "1" ]; then
  echo "=== Soak Health Check (since=$SINCE) ==="
  soak_rc=0
  soak_json="$("$QUACKCTL" health --since "$SINCE" --strict --json)" || soak_rc=$?
  if [ "$soak_rc" -ne 0 ]; then
    echo "FAIL: quackctl health --since $SINCE --strict --json exited $soak_rc" >&2
    exit 1
  fi
  # Evaluate the same snapshot twice so turns cannot cross the window boundary.
  scopes=("")
  if [[ -n "$SOAK_SHA" ]]; then scopes+=("$SOAK_SHA"); fi
  failed=0
  for revision in "${scopes[@]}"; do
    if ! printf '%s\n' "$soak_json" | python3 -c '
import json, math, sys
from decimal import Decimal, DecimalException

def unique_object(pairs):
    data = {}
    for key, value in pairs:
        if key in data:
            raise ValueError("duplicate JSON key")
        data[key] = value
    return data

def invalid_constant(_):
    raise ValueError("nonfinite JSON number")

try:
    data = json.load(sys.stdin, object_pairs_hook=unique_object, parse_float=Decimal, parse_constant=invalid_constant)
except (ValueError, DecimalException, RecursionError):
    print("FAIL: invalid soak health JSON", file=sys.stderr)
    sys.exit(1)
if not isinstance(data, dict):
    print("FAIL: soak health JSON is not an object", file=sys.stderr)
    sys.exit(1)
sha = sys.argv[1].lower()
builds = data.get("by_git_sha")
if not sha and not sys.argv[2] and isinstance(builds, dict):
    if any(isinstance(b, dict) and b.get("status") == "fail" for b in builds.values()):
        print("WARN: a build failed within this window. Check the installed revision with --sha.")
if sha:
    if not isinstance(builds, dict):
        sys.exit("FAIL: missing by_git_sha health rollups")
    # Quack records the 12-character build ID even when the caller has a full SHA.
    matches = [key for key in builds if key.lower().startswith(sha)
               or (len(key) == 12 and sha.startswith(key.lower()))]
    if not matches:
        print(f"  build {sha}: unobserved")
        sys.exit(0)
    if len(matches) != 1:
        sys.exit("FAIL: ambiguous build ID")
    data = builds[matches[0]]
    if not isinstance(data, dict) or data.get("git_sha") != matches[0]:
        sys.exit("FAIL: inconsistent build ID in health rollup")
    print(f"  build {sha}", flush=True)
counters = data.get("counters") if isinstance(data.get("counters"), dict) else {}
metrics = data.get("metrics") if isinstance(data.get("metrics"), dict) else {}
def opt_num(*keys):
    for k in keys:
        for src in (data, counters, metrics):
            v = src.get(k)
            if isinstance(v, (int, Decimal)) and not isinstance(v, bool):
                return float(v)
    return None
def num(*keys):
    v = opt_num(*keys)
    return v if v is not None else 0.0
violations = []
def count(*keys, required=False):
    values = [source[key] for source in (data, counters, metrics) for key in keys if key in source]
    if not values and not required:
        return 0
    if not values or any(
        type(value) not in (int, Decimal) or not 0 <= value < 2**64 or int(value) != value
        for value in values
    ) or any(value != values[0] for value in values):
        violations.append(f"{keys[0]} missing, invalid, or conflicting count")
        return 0
    return int(values[0])

st = data.get("status")
ok_flag = data.get("ok")
if ok_flag is False or str(st or "").lower() == "fail":
    violations.append(f"status={st!r} ok={ok_flag!r}")
for hv in data.get("hard_violations") or []:
    if isinstance(hv, dict):
        hv_code = hv.get("code", "unknown")
        hv_count = hv.get("count", 1)
        violations.append(f"hard_violation={hv_code}:{hv_count}")
se = count("self_echo_count", "self_echo")
pd = count("pcm24k_zero_dropout_count", "pcm24k_zero_dropout")
wd = opt_num("wake_eval_duty_p95_pct")
wtc = opt_num("wake_total_cpu_p95_pct", "eval_total_cpu_pct")
wr = count("wedged_resume_without_transcript_count", "wedged_resume_without_transcript")
ae = count("audible_empty_said_reply_count", "audible_empty_said_reply", required=True)
pp = count("pre_post_duplicate_audio_turns", "pre_post_duplicate_audio", required=True)
dt = count("duplicate_same_turn_tool_count", "duplicate_same_turn_tool", required=True)
sb = count("sub2s_local_vad_barge_in_count", "sub2s_local_vad_barge_in", required=True)
qp = count("query_pre_post_speech_turns", "query_pre_post_speech")
if se > 0:
    violations.append(f"self_echo={se}")
if pd > 0:
    violations.append(f"pcm24k_zero_dropout={pd}")
if wd is not None and wd > 25.0:
    violations.append(f"wake_eval_duty_p95_pct={wd}>25.0")
if wtc is not None and (not math.isfinite(wtc) or wtc > 25.0):
    violations.append(f"wake_total_cpu_p95_pct={wtc}>25.0")
if wr > 0:
    violations.append(f"wedged_resume_without_transcript={wr}")
if ae > 0:
    violations.append(f"audible_empty_said_reply_count={ae}")
if pp > 0:
    violations.append(f"pre_post_duplicate_audio_turns={pp}")
if dt > 0:
    violations.append(f"duplicate_same_turn_tool_count={dt}")
if sb >= 3:
    violations.append(f"sub2s_local_vad_barge_in_count={sb}>=3")
# Note: `query_pre_post_speech_turns` is surfaced as a warning/telemetry counter (aligned with
# `health.rs`), not a hard violation, because compound query turns can legitimately speak both
# before and after a read-only lookup tool.

total_turns = num("total_turns")
aec_active_turns = opt_num("aec_active_turns", "aec_active_turn_count", "playback_active_turns", "active_playback_turns")
aec_active_missing_erle = opt_num("aec_active_missing_erle_turns")
aec_erle_p50 = opt_num("aec_erle_p50_db", "aec_erle_db_p50", "aec_erle_db")
aec_erle_samples = opt_num("aec_erle_sample_count", "aec_erle_samples")
raw_aec_active = 0
raw_aec_active_missing = 0
raw_erle_samples = 0
for seq_k in ("turns", "traces"):
    seq = data.get(seq_k)
    if isinstance(seq, list):
        for t in seq:
            if not isinstance(t, dict):
                continue
            sp = t.get("spatial") if isinstance(t.get("spatial"), dict) else {}
            is_aec_active = bool(
                t.get("aec_active") is True
                or t.get("playback_active") is True
                or sp.get("aec_active") is True
                or sp.get("aec_active_any") is True
            )
            ev = t.get("aec_erle_db")
            has_finite_erle = isinstance(ev, (int, Decimal)) and not isinstance(ev, bool) and math.isfinite(float(ev))
            if has_finite_erle:
                raw_erle_samples += 1
            if is_aec_active:
                raw_aec_active += 1
                if not has_finite_erle:
                    raw_aec_active_missing += 1

aec_flag_active = bool(
    counters.get("aec_active") is True
    or counters.get("aec_active_any") is True
    or data.get("aec_active") is True
)
has_active_playback_turns = (
    (aec_active_turns is not None and aec_active_turns > 0)
    or (total_turns > 0 and aec_flag_active)
    or raw_aec_active > 0
)
if aec_erle_samples is not None:
    erle_count = int(aec_erle_samples)
elif aec_erle_p50 is not None:
    erle_count = max(1, raw_erle_samples)
else:
    erle_count = raw_erle_samples

missing_active_erle = int(aec_active_missing_erle) if aec_active_missing_erle is not None else raw_aec_active_missing
if missing_active_erle > 0:
    violations.append(
        f"aec_active_missing_erle_turns={missing_active_erle} (active-playback voice turn(s) missing AEC ERLE telemetry)"
    )
elif has_active_playback_turns and erle_count == 0:
    violations.append("aec_erle_sample_count=0 (active-playback voice turns missing AEC ERLE telemetry)")

if violations:
    print("FAIL: soak hard violation(s): " + ", ".join(violations), file=sys.stderr)
    sys.exit(1)
obs_str = f"{int(total_turns)} turns" if total_turns > 0 else "0 turns (unobserved)"
wd_str = f"{wd:.1f}%" if wd is not None else "n/a (unobserved)"
wtc_str = f", wake_total_cpu_p95_pct={wtc:.1f}%" if wtc is not None else ""
erle_str = f"{aec_erle_p50:.1f}dB" if aec_erle_p50 is not None else "n/a"
print(
    f"  soak health: clean (observations={obs_str}, self_echo={se:.0f}, "
    f"pcm24k_zero_dropout={pd:.0f}, "
    f"wake_eval_duty_p95_pct={wd_str}{wtc_str}, "
    f"wedged_resume_without_transcript={wr:.0f}, "
    f"audible_empty={ae:.0f}, pre_post_dup={pp:.0f}, dup_tool={dt:.0f}, "
    f"sub2s_barge={sb:.0f}, query_pre_post={qp:.0f}, "
    f"aec_erle_p50_db={erle_str}, aec_erle_sample_count={erle_count})"
)
' "$revision" "$SOAK_SHA"; then
      failed=1
    fi
  done
  exit "$failed"
fi
REMOTE
}

if [ "$LOCAL_MODE" = "1" ]; then
  LOCAL_ROOT=""
  if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_CANARY_ROOT:-}" ]; then
    LOCAL_ROOT="$QUACK_CANARY_ROOT"
  fi
  emit_check_script | \
    ROOT="$LOCAL_ROOT" \
    EXPECTED_SHA="$EXPECTED_SHA" \
    EXPECT_WEB="$EXPECT_WEB" \
    RUN_SOAK="$RUN_SOAK" \
    SOAK_SHA="$SOAK_SHA" \
    SINCE="$SINCE" \
    UI_SAMPLE_SECS="$UI_SAMPLE_SECS" \
    bash -s
else
  emit_check_script | ssh -o BatchMode=yes -o ConnectTimeout=10 -i "$SSH_KEY" "$TARGET" \
    "ROOT='' EXPECTED_SHA='$EXPECTED_SHA' EXPECT_WEB='$EXPECT_WEB' RUN_SOAK='$RUN_SOAK' SOAK_SHA='$SOAK_SHA' SINCE='$SINCE' UI_SAMPLE_SECS='$UI_SAMPLE_SECS' bash -s"
fi
