#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
set -euo pipefail

helper="$(cd "$(dirname "$0")/.." && pwd)/packaging/home-companion-audio-reboot.sh"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir "$scratch/bin"
# Only the stub systemctl can request a reboot, and runuser never changes identity.
cat > "$scratch/bin/systemctl" <<'STUB'
#!/bin/sh
case "$*" in
    "show -p ActiveState --value home-companion-update.service")
        echo "$UPDATE_STATE"
        exit "$SHOW_STATUS" ;;
    "--no-block reboot")
        exec reboot ;;
esac
exit 2
STUB
cat > "$scratch/bin/reboot" <<'STUB'
#!/bin/sh
echo reboot >> "$CALLS"
exit "$REBOOT_STATUS"
STUB
cat > "$scratch/bin/runuser" <<'STUB'
#!/bin/sh
[ "$1" = -u ] && [ "$2" = home-companion ] && [ "$3" = -- ] || exit 2
shift 3
exec "$@"
STUB
chmod +x "$scratch/bin/"*
for cmd in mktemp ln rm; do ln -s "$(command -v "$cmd")" "$scratch/bin/$cmd"; done

export CALLS="$scratch/calls" HC_UPTIME_FILE="$scratch/uptime"
export UPDATE_STATE=inactive SHOW_STATUS=0 REBOOT_STATUS=0 EXIT_CODE=exited EXIT_STATUS=6
marker="$scratch/audio-reboot"
invoke() { PATH="$scratch/bin" "$helper" "$marker"; }
clear_calls() { : > "$CALLS"; }
no_reboot() {
    clear_calls
    EXIT_STATUS=${1:-$EXIT_STATUS} invoke
    if [[ -s "$CALLS" || -e "$marker" || -L "$marker" ]]; then
        echo "unexpected reboot request or marker on exit $EXIT_STATUS (updater $UPDATE_STATE)" >&2
        return 1
    fi
}
echo '300.00 100.00' > "$HC_UPTIME_FILE"
if [[ ${1:-} = --negative-control ]]; then
    EXIT_STATUS=2 no_reboot 6
    exit 0
fi
for status in '' 0 2 4 5; do EXIT_STATUS=$status no_reboot; done
EXIT_CODE=killed no_reboot
for state in activating active reloading deactivating maintenance unknown ''; do
    UPDATE_STATE=$state no_reboot
done
SHOW_STATUS=1 no_reboot
echo '299.99 0.00' > "$HC_UPTIME_FILE"
no_reboot
echo 'unavailable' > "$HC_UPTIME_FILE"
no_reboot
echo '300.00 0.00' > "$HC_UPTIME_FILE"

for target in absent existing; do
    [[ $target != existing ]] || echo unchanged > "$scratch/$target"
    ln -s "$scratch/$target" "$marker"
    clear_calls
    invoke
    [[ ! -s "$CALLS" && -L "$marker" ]]
    rm "$marker"
done
[[ ! -e "$scratch/absent" && $(cat "$scratch/existing") = unchanged ]]

# The first eligible stop claims the marker, including when two hooks overlap.
clear_calls
invoke & first=$!
invoke & second=$!
wait "$first"
wait "$second"
[[ $(cat "$CALLS") = reboot && -f "$marker" ]]
invoke
[[ $(cat "$CALLS") = reboot ]]
rm "$marker"
clear_calls
REBOOT_STATUS=1 invoke
[[ $(cat "$CALLS") = reboot && ! -e "$marker" ]]
clear_calls
UPDATE_STATE=failed invoke
[[ $(cat "$CALLS") = reboot && -f "$marker" ]]
[[ -z $(compgen -G "$marker.*") ]]
echo 'test-audio-reboot: ok'
