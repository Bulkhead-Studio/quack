# Automated Encrypted Backups with Home Assistant

Project Quack protects your appliance settings, timers, alarms, AI/music accounts, camera presets, and custom characters with **client-side authenticated encryption** (`AES-256-GCM` + `HKDF-SHA256`, `.quack-backup` format).

Because backups are encrypted **before leaving your Quack unit**, you can safely store them in Home Assistant and let Home Assistant's existing backup schedule (Nabu Casa Cloud, Google Drive, NAS, or S3) copy them off-site—with **zero extra cloud logins** on Quack.

---

## How It Works

1. **Emergency Recovery Key (Emergency Kit):** Generated on-device (`0600` in `<state_dir>/backup-recovery.key`). Only someone holding this key can decrypt a `.quack-backup` file. Save it in your password manager before relying on backups.
2. **Scoped Read-Only Pull Token:** An optional Bearer token that is accepted **only** on `GET /api/backup/latest`. It cannot view device state, run tools, read your Recovery Key, or trigger restores.
3. **Zero-Churn `ETag` Caching:** Home Assistant sends `If-None-Match` with the previous `ETag`. If nothing changed on your Quack unit since the last backup, Quack replies `304 Not Modified`—writing **0 bytes** and putting zero wear on eMMC storage.

---

## 2-Minute Home Assistant Setup

### Step 1: Save Your Recovery Key & Generate a Pull Token

1. Open the **Quack Companion** on your phone (or browser) and go to the **Accounts** tab.
2. In the **Backup & Restore** card:
   - Tap **Show / Save Emergency Kit** and store your **Recovery Key** somewhere safe (e.g. password manager).
   - Expand **Automatic Home Assistant Backup** and tap **Generate HA Pull Token**.
   - Copy the generated token (and your unit's URL, e.g. `http://192.0.2.10:8080` or your Tailscale Serve URL).

### Step 2: Add Secrets & `shell_command` to Home Assistant

In Home Assistant's `/config/secrets.yaml`:

```yaml
quack_backup_url: "http://192.0.2.10:8080/api/backup/latest"
quack_backup_token: "PASTE_YOUR_PULL_TOKEN_HERE"
```

> **Tip:** Replace `192.0.2.10:8080` with your Quack unit's LAN IP (or `https://<unit>.<tailnet>.ts.net` if using `tailscale serve`). To keep backups small (~tens of KB instead of multi-MB) by excluding downloadable character/sound packs, append `?include_packs=false` to the URL.

In Home Assistant's `/config/configuration.yaml`:

```yaml
shell_command:
  pull_quack_backup: >-
    sh -c '
    mkdir -p /config/quack_backups &&
    ETAG_FILE=/config/quack_backups/quack.etag &&
    OLD_ETAG=$(cat "$ETAG_FILE" 2>/dev/null || true) &&
    HDR_FILE=/config/quack_backups/.headers.tmp &&
    OUT_TMP=/config/quack_backups/.quack-backup.tmp &&
    CODE=$(curl -fsS -D "$HDR_FILE" -o "$OUT_TMP" -w "%{http_code}"
    -H "Authorization: Bearer {{ token }}"
    ${OLD_ETAG:+-H "If-None-Match: $OLD_ETAG"}
    "{{ url }}" || echo "000") &&
    if [ "$CODE" = "200" ]; then
      mv "$OUT_TMP" /config/quack_backups/quack-latest.quack-backup &&
      grep -i "^etag:" "$HDR_FILE" | sed -E "s/^[^:]+:[[:space:]]*//; s/\r$//" > "$ETAG_FILE";
    elif [ "$CODE" = "304" ]; then
      rm -f "$OUT_TMP";
    else
      rm -f "$OUT_TMP"; exit 1;
    fi &&
    rm -f "$HDR_FILE"
    '
```

Reload **YAML configuration** in Home Assistant (*Developer Tools → YAML → Shell Command*, or restart Home Assistant).

### Step 3: Schedule the Nightly Automation (or Blueprint)

Paste this automation into `/config/automations.yaml` (or create it via **Settings → Automations & Scenes → Create Automation → Edit in YAML**):

```yaml
alias: Quack Nightly Encrypted Backup
description: Pull encrypted .quack-backup from Quack unit into /config/quack_backups before HA backup runs
mode: single
triggers:
  - trigger: time
    at: "03:15:00"
actions:
  - action: shell_command.pull_quack_backup
    data:
      url: !secret quack_backup_url
      token: !secret quack_backup_token
```

#### Optional Reusable Blueprint

Save as `/config/blueprints/automation/quack/nightly_backup.yaml` if you manage multiple Quack units:

```yaml
blueprint:
  name: Quack Nightly Encrypted Backup
  description: Pulls an ETag-cached encrypted .quack-backup from a Quack display into /config/quack_backups.
  domain: automation
  input:
    backup_time:
      name: Backup Time
      default: "03:15:00"
      selector:
        time: {}
    backup_url:
      name: Quack Backup URL
      description: e.g. http://192.0.2.10:8080/api/backup/latest
      selector:
        text: {}
    pull_token:
      name: Scoped Read-Only Pull Token
      selector:
        text:
          multiline: false

mode: single
triggers:
  - trigger: time
    at: !input backup_time
actions:
  - action: shell_command.pull_quack_backup
    data:
      url: !input backup_url
      token: !input pull_token
```

Because `/config/quack_backups/quack-latest.quack-backup` lives inside Home Assistant's `/config` directory, Home Assistant's built-in nightly backup automatically archives it to **Home Assistant Cloud (Nabu Casa), Google Drive, NAS, or S3**.

---

## Restoring onto a Fresh or Reset Unit

### Option A: Companion PWA (Recommended)

1. Pair your phone with the new or reset Quack display and open the **Accounts** tab.
2. In the **Backup & Restore** card under **Restore from Backup**:
   - Paste your **Recovery Key** (from your Emergency Kit).
   - Select your `.quack-backup` file (downloaded from `/config/quack_backups/` or from your Home Assistant backup archive).
   - Tap **Restore Backup**.
3. Restart `home-companion` on the unit (if prompted) so restored declarative config and credentials take effect cleanly.

### Option B: CLI (`quackctl`)

On the unit over SSH or local shell:

```bash
quackctl backup restore \
  --archive /path/to/quack-latest.quack-backup \
  --recovery-key-file /path/to/quack-recovery-key.txt
```

---

## Security Notes

- **Rotating the Pull Token:** Tap **Generate HA Pull Token** again in the Companion PWA at any time to immediately invalidate the previous pull token and update `/config/secrets.yaml` in Home Assistant.
- **Zero-Knowledge Guarantee:** Your Recovery Key is never sent to Home Assistant or stored inside the `.quack-backup` archive. Keep your Emergency Kit safe—without it, encrypted backups cannot be decrypted.
