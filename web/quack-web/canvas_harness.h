// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
//
// Host-enforced offline CSP for Quack canvas documents. The Rust renderer supplies
// the same palette and bridge for every generated, saved and built-in document.

#ifndef HC_WEB_CANVAS_HARNESS_H
#define HC_WEB_CANVAS_HARNESS_H

#define HCW_CANVAS_MAX_HTML_BYTES  (128u * 1024u)
#define HCW_CANVAS_MAX_ASSET_BYTES (8u * 1024u * 1024u)
#define HCW_CANVAS_DEFAULT_BASE_URL "quack-asset://canvas/"

// Strict offline CSP: blocks arbitrary external network fetches while permitting
// self-contained inline scripts/styles and canonical read-only quack-asset:// media.
static const char hcw_canvas_csp_meta[] =
    "<meta charset=\"utf-8\">"
    "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no\">"
    "<meta http-equiv=\"Content-Security-Policy\" content=\""
    "default-src 'none'; "
    "script-src 'unsafe-inline'; "
    "style-src 'unsafe-inline'; "
    "img-src 'self' data: quack-asset:; "
    "media-src 'self' data: quack-asset:; "
    "font-src 'self' data: quack-asset:\">";

#endif
