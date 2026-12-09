#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Strictly 0 dB silent post-deploy health & parity check for a ThinkSmart host.
set -euo pipefail
cd "$(dirname "$0")/.."

TARGET=""
EXPECT_WEB=0
RUN_SOAK=0
SINCE="24h"
SSH_KEY="${HOME}/.ssh/id_ed25519"

usage() {
  echo "Usage: $0 <user@host> [--expect-web] [--soak] [--since 24h] [--ssh-key path]"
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
    --since)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      SINCE="$2"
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

[ -n "$TARGET" ] || { usage >&2; exit 2; }
case "$SINCE" in
  ''|*[!0-9a-zA-Z]*)
    echo "Invalid --since window: $SINCE (expected e.g. 24h, 6h, 7d)" >&2
    exit 2
    ;;
esac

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

ssh -o BatchMode=yes -o ConnectTimeout=10 -i "$SSH_KEY" "$TARGET" \
  "EXPECTED_SHA='$EXPECTED_SHA' EXPECT_WEB='$EXPECT_WEB' RUN_SOAK='$RUN_SOAK' SINCE='$SINCE' bash -s" <<'REMOTE'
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

echo "=== Canary Check ($HOSTNAME) ==="
check_unit quack.service
if [ "$EXPECT_WEB" = "1" ]; then
  check_unit quack-web.service
fi

for bin in /opt/quack/quack /opt/quack/quackctl /opt/quack/quack-video-player; do
  [ -x "$bin" ] || { echo "FAIL: missing or non-executable $bin" >&2; exit 1; }
  if ! ldd_out="$(ldd "$bin" 2>&1)" || [[ "$ldd_out" == *"not found"* ]]; then
    echo "FAIL: dynamic link check failed for $bin: $ldd_out" >&2
    exit 1
  fi
done
echo "  ldd: clean"

# Operators run `quackctl` from PATH (/usr/local/bin) first; check the same binary they use.
QUACKCTL=/opt/quack/quackctl
if [ -x /usr/local/bin/quackctl ]; then
  QUACKCTL=/usr/local/bin/quackctl
fi
qc_rc=0
qc_probe="$("$QUACKCTL" health --since 1h --json 2>&1)" || qc_rc=$?
if [ "$qc_rc" -ne 0 ] && grep -Fq "unknown subcommand" <<<"$qc_probe"; then
  echo "FAIL: $QUACKCTL lacks the \`health\` subcommand (stale quackctl; reinstall to match /opt/quack)" >&2
  exit 1
fi
echo "  quackctl: $QUACKCTL (health available)"

actual_sha="$(sha256sum /var/lib/quack/prompts/voice_rules.md | awk '{print $1}')"
echo "  voice_rules.md sha256: $actual_sha"
[ "$actual_sha" = "$EXPECTED_SHA" ] || {
  echo "FAIL: voice_rules.md sha256=$actual_sha expected=$EXPECTED_SHA" >&2
  exit 1
}

if grep -nE '^\s*(dir|state_dir|locales_dir|characters_dir|packs_dir)\s*=\s*"/(var/lib|opt)/home-companion' /etc/quack/quack.toml >/dev/null 2>&1; then
  echo "FAIL: legacy home-companion path remains in /etc/quack/quack.toml" >&2
  exit 1
fi
echo "  config paths: canonical"

if [ -e /var/lib/quack/ha-auth.lock ]; then
  owner_mode="$(stat -c '%U:%G:%a' /var/lib/quack/ha-auth.lock)"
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

pack_dir="/usr/share/quack/wakewords/whisper-wake"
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

packs=/var/lib/quack/packs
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

if [ "$RUN_SOAK" = "1" ]; then
  echo "=== Soak Health Check (since=$SINCE) ==="
  soak_rc=0
  soak_json="$("$QUACKCTL" health --since "$SINCE" --strict --json)" || soak_rc=$?
  if [ "$soak_rc" -ne 0 ]; then
    echo "FAIL: quackctl health --since $SINCE --strict --json exited $soak_rc" >&2
    printf '%s\n' "$soak_json" >&2
    exit 1
  fi
  if ! printf '%s\n' "$soak_json" | python3 -c '
import json, sys
data = json.load(sys.stdin)
if not isinstance(data, dict):
    print("FAIL: soak health JSON is not an object", file=sys.stderr)
    sys.exit(1)
counters = data.get("counters") if isinstance(data.get("counters"), dict) else data
metrics = data.get("metrics") if isinstance(data.get("metrics"), dict) else {}
def num(*keys):
    for k in keys:
        for src in (data, counters, metrics):
            v = src.get(k)
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v)
    return 0.0
violations = []
st = data.get("status")
ok_flag = data.get("ok")
if ok_flag is False or str(st or "").lower() == "fail":
    violations.append(f"status={st!r} ok={ok_flag!r}")
for hv in data.get("hard_violations") or []:
    if isinstance(hv, dict):
        violations.append(f"hard_violation={hv.get('code', 'unknown')}:{hv.get('count', 1)}")
se = num("self_echo_count", "self_echo")
pd = num("pcm24k_zero_dropout_count", "pcm24k_zero_dropout")
wd = num("wake_eval_duty_p95_pct")
wr = num("wedged_resume_without_transcript_count", "wedged_resume_without_transcript")
if se > 0:
    violations.append(f"self_echo={se}")
if pd > 0:
    violations.append(f"pcm24k_zero_dropout={pd}")
if wd > 25.0:
    violations.append(f"wake_eval_duty_p95_pct={wd}>25.0")
if wr > 0:
    violations.append(f"wedged_resume_without_transcript={wr}")
if violations:
    print("FAIL: soak hard violation(s): " + ", ".join(violations), file=sys.stderr)
    sys.exit(1)
print(
    f"  soak health: clean (self_echo={se:.0f}, "
    f"pcm24k_zero_dropout={pd:.0f}, "
    f"wake_eval_duty_p95_pct={wd:.1f}%, "
    f"wedged_resume_without_transcript={wr:.0f})"
)
'; then
    exit 1
  fi
fi
REMOTE
