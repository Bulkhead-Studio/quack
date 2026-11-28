# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Switch from msm-firmware-loader.service (shell forks) to native quack-fw-loader.service.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
fi

has_msm_loader() {
    local p
    for p in \
        "${TARGET_ROOT}/etc/systemd/system/msm-firmware-loader.service" \
        "${TARGET_ROOT}/lib/systemd/system/msm-firmware-loader.service" \
        "${TARGET_ROOT}/usr/lib/systemd/system/msm-firmware-loader.service"; do
        if [ -e "$p" ]; then
            return 0
        fi
    done
    if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ]; then
        if systemctl list-unit-files msm-firmware-loader.service --no-legend 2>/dev/null | grep -q '^msm-firmware-loader\.service'; then
            return 0
        fi
    fi
    return 1
}

if [ -x "${TARGET_ROOT}/usr/local/sbin/quack-fw-loader" ] && has_msm_loader; then
    if [ -n "$TARGET_ROOT" ]; then
        systemctl --root="$TARGET_ROOT" disable msm-firmware-loader.service 2>/dev/null || true
        if [ -f "${TARGET_ROOT}/etc/systemd/system/quack-fw-loader.service" ]; then
            systemctl --root="$TARGET_ROOT" enable quack-fw-loader.service
        fi
    elif [ -d /run/systemd/system ]; then
        systemctl disable msm-firmware-loader.service 2>/dev/null || true
        systemctl enable quack-fw-loader.service
    else
        rm -f /etc/systemd/system/sysinit.target.wants/msm-firmware-loader.service \
              /etc/systemd/system/multi-user.target.wants/msm-firmware-loader.service
        if [ -f /etc/systemd/system/quack-fw-loader.service ]; then
            mkdir -p /etc/systemd/system/sysinit.target.wants
            ln -sf /etc/systemd/system/quack-fw-loader.service /etc/systemd/system/sysinit.target.wants/quack-fw-loader.service
        fi
    fi
fi
