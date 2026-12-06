/* SPDX-License-Identifier: GPL-3.0-or-later */
/* SPDX-FileCopyrightText: 2026 Guy Dahan */

#ifndef QUACK_UXPLAY_PLIST_TRACK_H
#define QUACK_UXPLAY_PLIST_TRACK_H

#include <plist/plist.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

typedef struct plist_track_stats_s {
    long open_roots;
    long open_strings;
    long open_serialized;
    long wrong_frees;
    long double_frees;
    long total_roots;
    long total_strings;
    long total_serialized;
} plist_track_stats_t;

void plist_track_reset(void);
void plist_track_get_stats(plist_track_stats_t *out);

plist_err_t track_plist_from_bin(const char *plist_bin, uint32_t length, plist_t *plist);
plist_err_t track_plist_from_xml(const char *plist_xml, uint32_t length, plist_t *plist);
plist_t track_plist_new_dict(void);
plist_t track_plist_new_array(void);
plist_t track_plist_new_string(const char *val);
plist_t track_plist_new_bool(uint8_t val);
plist_t track_plist_new_uint(uint64_t val);
plist_t track_plist_new_int(int64_t val);
plist_t track_plist_new_real(double val);
plist_t track_plist_new_data(const char *val, uint64_t length);
plist_t track_plist_new_date(int32_t sec, int32_t usec);
plist_t track_plist_new_uid(uint64_t val);
void track_plist_dict_set_item(plist_t node, const char *key, plist_t item);
void track_plist_array_append_item(plist_t node, plist_t item);
void track_plist_free(plist_t node);
void track_plist_get_string_val(plist_t node, char **val);
void track_plist_get_key_val(plist_t node, char **val);
void track_plist_get_data_val(plist_t node, char **val, uint64_t *length);
plist_err_t track_plist_to_xml(plist_t plist, char **plist_xml, uint32_t *length);
plist_err_t track_plist_to_bin(plist_t plist, char **plist_bin, uint32_t *length);
void track_plist_mem_free(void *ptr);
void track_free(void *ptr);

#ifndef QUACK_PLIST_TRACK_IMPL
#define plist_from_bin(b, l, p) track_plist_from_bin((b), (l), (p))
#define plist_from_xml(x, l, p) track_plist_from_xml((x), (l), (p))
#define plist_new_dict() track_plist_new_dict()
#define plist_new_array() track_plist_new_array()
#define plist_new_string(v) track_plist_new_string((v))
#define plist_new_bool(v) track_plist_new_bool((v))
#define plist_new_uint(v) track_plist_new_uint((v))
#define plist_new_int(v) track_plist_new_int((v))
#define plist_new_real(v) track_plist_new_real((v))
#define plist_new_data(v, l) track_plist_new_data((v), (l))
#define plist_new_date(s, u) track_plist_new_date((s), (u))
#define plist_new_uid(v) track_plist_new_uid((v))
#define plist_dict_set_item(n, k, i) track_plist_dict_set_item((n), (k), (i))
#define plist_array_append_item(n, i) track_plist_array_append_item((n), (i))
#define plist_free(n) track_plist_free((n))
#define plist_get_string_val(n, v) track_plist_get_string_val((n), (v))
#define plist_get_key_val(n, v) track_plist_get_key_val((n), (v))
#define plist_get_data_val(n, v, l) track_plist_get_data_val((n), (v), (l))
#define plist_to_xml(p, x, l) track_plist_to_xml((p), (x), (l))
#define plist_to_bin(p, b, l) track_plist_to_bin((p), (b), (l))
#define plist_mem_free(p) track_plist_mem_free((p))
#define free(p) track_free((p))
#endif

#endif
