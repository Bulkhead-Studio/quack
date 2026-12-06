/* SPDX-License-Identifier: GPL-3.0-or-later */
/* SPDX-FileCopyrightText: 2026 Guy Dahan */

#define QUACK_PLIST_TRACK_IMPL 1
#include "plist_track.h"

#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

#define TRACK_CAP 8192

typedef struct ptr_slot_s {
    const void *ptr;
    bool used;
} ptr_slot_t;

static pthread_mutex_t g_track_mu = PTHREAD_MUTEX_INITIALIZER;
static ptr_slot_t g_roots[TRACK_CAP];
static ptr_slot_t g_children[TRACK_CAP];
static ptr_slot_t g_strings[TRACK_CAP];
static ptr_slot_t g_serialized[TRACK_CAP];
static plist_track_stats_t g_stats;

static void slot_add(ptr_slot_t *tbl, const void *ptr, long *open_counter, long *total_counter) {
    if (!ptr) {
        return;
    }
    for (int i = 0; i < TRACK_CAP; i++) {
        if (!tbl[i].used) {
            tbl[i].ptr = ptr;
            tbl[i].used = true;
            if (open_counter) {
                (*open_counter)++;
            }
            if (total_counter) {
                (*total_counter)++;
            }
            return;
        }
    }
    fprintf(stderr, "plist_track: tracking table overflow (%d)\n", TRACK_CAP);
    abort();
}

static bool slot_remove(ptr_slot_t *tbl, const void *ptr, long *open_counter) {
    if (!ptr) {
        return false;
    }
    for (int i = 0; i < TRACK_CAP; i++) {
        if (tbl[i].used && tbl[i].ptr == ptr) {
            tbl[i].used = false;
            tbl[i].ptr = NULL;
            if (open_counter) {
                (*open_counter)--;
            }
            return true;
        }
    }
    return false;
}

static void record_root(plist_t node) {
    if (!node) {
        return;
    }
    pthread_mutex_lock(&g_track_mu);
    (void) slot_remove(g_children, node, NULL);
    slot_add(g_roots, node, &g_stats.open_roots, &g_stats.total_roots);
    pthread_mutex_unlock(&g_track_mu);
}

void plist_track_reset(void) {
    pthread_mutex_lock(&g_track_mu);
    for (int i = 0; i < TRACK_CAP; i++) {
        g_roots[i].used = false;
        g_roots[i].ptr = NULL;
        g_children[i].used = false;
        g_children[i].ptr = NULL;
        g_strings[i].used = false;
        g_strings[i].ptr = NULL;
        g_serialized[i].used = false;
        g_serialized[i].ptr = NULL;
    }
    g_stats.open_roots = 0;
    g_stats.open_strings = 0;
    g_stats.open_serialized = 0;
    g_stats.wrong_frees = 0;
    g_stats.double_frees = 0;
    g_stats.total_roots = 0;
    g_stats.total_strings = 0;
    g_stats.total_serialized = 0;
    pthread_mutex_unlock(&g_track_mu);
}

void plist_track_get_stats(plist_track_stats_t *out) {
    if (!out) {
        return;
    }
    pthread_mutex_lock(&g_track_mu);
    *out = g_stats;
    pthread_mutex_unlock(&g_track_mu);
}

plist_err_t track_plist_from_bin(const char *plist_bin, uint32_t length, plist_t *plist) {
    plist_err_t err = plist_from_bin(plist_bin, length, plist);
    if (plist && *plist) {
        record_root(*plist);
    }
    return err;
}

plist_err_t track_plist_from_xml(const char *plist_xml, uint32_t length, plist_t *plist) {
    plist_err_t err = plist_from_xml(plist_xml, length, plist);
    if (plist && *plist) {
        record_root(*plist);
    }
    return err;
}

plist_t track_plist_new_dict(void) {
    plist_t n = plist_new_dict();
    record_root(n);
    return n;
}

plist_t track_plist_new_array(void) {
    plist_t n = plist_new_array();
    record_root(n);
    return n;
}

plist_t track_plist_new_string(const char *val) {
    plist_t n = plist_new_string(val);
    record_root(n);
    return n;
}

plist_t track_plist_new_bool(uint8_t val) {
    plist_t n = plist_new_bool(val);
    record_root(n);
    return n;
}

plist_t track_plist_new_uint(uint64_t val) {
    plist_t n = plist_new_uint(val);
    record_root(n);
    return n;
}

plist_t track_plist_new_int(int64_t val) {
    plist_t n = plist_new_int(val);
    record_root(n);
    return n;
}

plist_t track_plist_new_real(double val) {
    plist_t n = plist_new_real(val);
    record_root(n);
    return n;
}

plist_t track_plist_new_data(const char *val, uint64_t length) {
    plist_t n = plist_new_data(val, length);
    record_root(n);
    return n;
}

plist_t track_plist_new_date(int32_t sec, int32_t usec) {
    plist_t n = plist_new_date(sec, usec);
    record_root(n);
    return n;
}

plist_t track_plist_new_uid(uint64_t val) {
    plist_t n = plist_new_uid(val);
    record_root(n);
    return n;
}

void track_plist_dict_set_item(plist_t node, const char *key, plist_t item) {
    if (item) {
        pthread_mutex_lock(&g_track_mu);
        if (slot_remove(g_roots, item, &g_stats.open_roots)) {
            slot_add(g_children, item, NULL, NULL);
        }
        pthread_mutex_unlock(&g_track_mu);
    }
    plist_dict_set_item(node, key, item);
}

void track_plist_array_append_item(plist_t node, plist_t item) {
    if (item) {
        pthread_mutex_lock(&g_track_mu);
        if (slot_remove(g_roots, item, &g_stats.open_roots)) {
            slot_add(g_children, item, NULL, NULL);
        }
        pthread_mutex_unlock(&g_track_mu);
    }
    plist_array_append_item(node, item);
}

static void unregister_descendants_locked(plist_t node) {
    if (!node) {
        return;
    }
    plist_type t = plist_get_node_type(node);
    if (t == PLIST_ARRAY) {
        uint32_t n = plist_array_get_size(node);
        for (uint32_t i = 0; i < n; i++) {
            plist_t child = plist_array_get_item(node, i);
            (void) slot_remove(g_children, child, NULL);
            unregister_descendants_locked(child);
        }
    } else if (t == PLIST_DICT) {
        plist_dict_iter it = NULL;
        plist_dict_new_iter(node, &it);
        if (it) {
            plist_t child = NULL;
            do {
                plist_dict_next_item(node, it, NULL, &child);
                if (child) {
                    (void) slot_remove(g_children, child, NULL);
                    unregister_descendants_locked(child);
                }
            } while (child);
            free(it);
        }
    }
}

void track_plist_free(plist_t node) {
    if (!node) {
        return;
    }
    pthread_mutex_lock(&g_track_mu);
    if (slot_remove(g_roots, node, &g_stats.open_roots)) {
        unregister_descendants_locked(node);
    } else if (slot_remove(g_children, node, NULL)) {
        g_stats.wrong_frees++;
        fprintf(stderr, "plist_track: plist_free called on child node %p\n", (void *) node);
    } else {
        g_stats.double_frees++;
        fprintf(stderr, "plist_track: plist_free called on untracked/freed node %p\n", (void *) node);
    }
    pthread_mutex_unlock(&g_track_mu);
    plist_free(node);
}

void track_plist_get_string_val(plist_t node, char **val) {
    plist_get_string_val(node, val);
    if (val && *val) {
        pthread_mutex_lock(&g_track_mu);
        slot_add(g_strings, *val, &g_stats.open_strings, &g_stats.total_strings);
        pthread_mutex_unlock(&g_track_mu);
    }
}

void track_plist_get_key_val(plist_t node, char **val) {
    plist_get_key_val(node, val);
    if (val && *val) {
        pthread_mutex_lock(&g_track_mu);
        slot_add(g_strings, *val, &g_stats.open_strings, &g_stats.total_strings);
        pthread_mutex_unlock(&g_track_mu);
    }
}

void track_plist_get_data_val(plist_t node, char **val, uint64_t *length) {
    plist_get_data_val(node, val, length);
    if (val && *val) {
        pthread_mutex_lock(&g_track_mu);
        slot_add(g_strings, *val, &g_stats.open_strings, &g_stats.total_strings);
        pthread_mutex_unlock(&g_track_mu);
    }
}

plist_err_t track_plist_to_xml(plist_t plist, char **plist_xml, uint32_t *length) {
    plist_err_t err = plist_to_xml(plist, plist_xml, length);
    if (plist_xml && *plist_xml) {
        pthread_mutex_lock(&g_track_mu);
        slot_add(g_serialized, *plist_xml, &g_stats.open_serialized, &g_stats.total_serialized);
        pthread_mutex_unlock(&g_track_mu);
    }
    return err;
}

plist_err_t track_plist_to_bin(plist_t plist, char **plist_bin, uint32_t *length) {
    plist_err_t err = plist_to_bin(plist, plist_bin, length);
    if (plist_bin && *plist_bin) {
        pthread_mutex_lock(&g_track_mu);
        slot_add(g_serialized, *plist_bin, &g_stats.open_serialized, &g_stats.total_serialized);
        pthread_mutex_unlock(&g_track_mu);
    }
    return err;
}

void track_plist_mem_free(void *ptr) {
    if (!ptr) {
        return;
    }
    pthread_mutex_lock(&g_track_mu);
    bool removed = slot_remove(g_strings, ptr, &g_stats.open_strings) ||
                   slot_remove(g_serialized, ptr, &g_stats.open_serialized);
    if (!removed) {
        g_stats.wrong_frees++;
        fprintf(stderr, "plist_track: plist_mem_free called on untracked ptr %p\n", ptr);
    }
    pthread_mutex_unlock(&g_track_mu);
    plist_mem_free(ptr);
}

void track_free(void *ptr) {
    if (!ptr) {
        return;
    }
    pthread_mutex_lock(&g_track_mu);
    bool was_plist_mem = slot_remove(g_strings, ptr, &g_stats.open_strings) ||
                         slot_remove(g_serialized, ptr, &g_stats.open_serialized);
    bool was_plist_node = slot_remove(g_roots, ptr, &g_stats.open_roots) ||
                          slot_remove(g_children, ptr, NULL);
    if (was_plist_mem || was_plist_node) {
        g_stats.wrong_frees++;
        fprintf(stderr, "plist_track: free() called on plist ptr %p (mem=%d node=%d)\n",
                ptr, (int) was_plist_mem, (int) was_plist_node);
    }
    pthread_mutex_unlock(&g_track_mu);
    if (was_plist_mem) {
        plist_mem_free(ptr);
        return;
    }
    if (was_plist_node) {
        return;
    }
    free(ptr);
}
