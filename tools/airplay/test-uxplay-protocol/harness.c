/* SPDX-License-Identifier: GPL-3.0-or-later */
/* SPDX-FileCopyrightText: 2026 Guy Dahan */

#include "plist_track.h"

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

/* Include the patched UxPlay raop implementation directly so both public APIs
 * (including live TCP httpd loops) and internal static protocol/parser helpers
 * are compiled under identical flags and tracked by plist_track. */
#include "raop.c"

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);      \
            exit(1);                                                             \
        }                                                                        \
    } while (0)

typedef struct test_cb_state_s {
    int video_play_calls;
    int video_stop_calls;
    int video_scrub_calls;
    int video_rate_calls;
    int video_reset_calls;
    reset_type_t last_reset_type;
    int conn_reset_calls;
    int acquire_info_calls;
    double acquire_duration;
    double acquire_position;
    float last_play_pos;
    char last_play_loc[512];
    int set_volume_calls;
    float last_volume;
    int playlist_remove_calls;
    float playlist_remove_pos;
    int null_log_count;
    int hls_missing_log_count;
} test_cb_state_t;

static void cb_audio_process(void *cls, raop_ntp_t *ntp, audio_decode_struct *data) {
    (void) cls;
    (void) ntp;
    (void) data;
}

static void cb_video_process(void *cls, raop_ntp_t *ntp, video_decode_struct *data) {
    (void) cls;
    (void) ntp;
    (void) data;
}

static void cb_conn_reset(void *cls, int reason) {
    (void) reason;
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->conn_reset_calls++;
}

static void cb_video_reset(void *cls, reset_type_t reset_type) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->video_reset_calls++;
    st->last_reset_type = reset_type;
}

static void cb_on_video_play(void *cls, const char *location, const float start_position) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->video_play_calls++;
    st->last_play_pos = start_position;
    snprintf(st->last_play_loc, sizeof(st->last_play_loc), "%s", location ? location : "");
}

static void cb_on_video_stop(void *cls) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->video_stop_calls++;
}

static void cb_on_video_scrub(void *cls, const float position) {
    (void) position;
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->video_scrub_calls++;
}

static void cb_on_video_rate(void *cls, const float rate) {
    (void) rate;
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->video_rate_calls++;
}

static void cb_on_video_acquire_playback_info(void *cls, playback_info_t *info) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->acquire_info_calls++;
    memset(info, 0, sizeof(*info));
    info->duration = st->acquire_duration;
    info->position = st->acquire_position;
    info->seek_start = 0.0;
    info->seek_duration = (info->duration > 0.0) ? info->duration : 0.0;
    info->rate = 1.0f;
    info->ready_to_play = true;
    info->playback_buffer_full = true;
    info->playback_likely_to_keep_up = true;
}

static float cb_on_video_playlist_remove(void *cls) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->playlist_remove_calls++;
    return st->playlist_remove_pos;
}

static double cb_audio_set_client_volume(void *cls) {
    (void) cls;
    return -12.0;
}

static void cb_audio_set_volume(void *cls, float volume) {
    test_cb_state_t *st = (test_cb_state_t *) cls;
    st->set_volume_calls++;
    st->last_volume = volume;
}

static void cb_log(void *cls, int level, const char *msg) {
    (void) level;
    test_cb_state_t *st = (test_cb_state_t *) cls;
    if (!msg || strstr(msg, "(null)") != NULL) {
        st->null_log_count++;
    }
    if (msg && strstr(msg, "hls_get_current_video") != NULL) {
        st->hls_missing_log_count++;
    }
}

static char g_keyfile_path[256] = { '\0' };

struct dnssd_s {
    char *name;
    int name_len;
    char *hw_addr;
    int hw_addr_len;
    char *pk;
};

dnssd_t *dnssd_init(const char *name, int name_len, const char *hw_addr, int hw_addr_len, int *error, unsigned char pin_pw) {
    (void) pin_pw;
    if (error) {
        *error = 0;
    }
    dnssd_t *d = (dnssd_t *) calloc(1, sizeof(dnssd_t));
    CHECK(d != NULL);
    d->name = (char *) calloc((size_t) name_len + 1U, 1U);
    d->hw_addr = (char *) malloc((size_t) hw_addr_len);
    CHECK(d->name != NULL && d->hw_addr != NULL);
    memcpy(d->name, name, (size_t) name_len);
    d->name_len = name_len;
    memcpy(d->hw_addr, hw_addr, (size_t) hw_addr_len);
    d->hw_addr_len = hw_addr_len;
    return d;
}

void dnssd_destroy(dnssd_t *dnssd) {
    if (!dnssd) {
        return;
    }
    free(dnssd->name);
    free(dnssd->hw_addr);
    free(dnssd);
}

const char *dnssd_get_raop_txt(dnssd_t *dnssd, int *length) {
    (void) dnssd;
    static const char txt[] = "\x09md=0,1,2\x0c" "am=AppleTV3,2";
    *length = (int) sizeof(txt) - 1;
    return txt;
}

const char *dnssd_get_airplay_txt(dnssd_t *dnssd, int *length) {
    (void) dnssd;
    static const char txt[] = "\x0f" "model=AppleTV3,2";
    *length = (int) sizeof(txt) - 1;
    return txt;
}

const char *dnssd_get_name(dnssd_t *dnssd, int *length) {
    *length = dnssd->name_len;
    return dnssd->name;
}

const char *dnssd_get_hw_addr(dnssd_t *dnssd, int *length) {
    *length = dnssd->hw_addr_len;
    return dnssd->hw_addr;
}

uint64_t dnssd_get_airplay_features(dnssd_t *dnssd) {
    (void) dnssd;
    return 0x27fULL;
}

void dnssd_set_pk(dnssd_t *dnssd, char *pk_str) {
    dnssd->pk = pk_str;
}

static raop_t *create_test_raop(test_cb_state_t *st, int nohold) {
    memset(st, 0, sizeof(*st));
    st->acquire_duration = 120.0;
    st->acquire_position = 15.0;
    st->playlist_remove_pos = 43.25f;

    raop_callbacks_t cbs;
    memset(&cbs, 0, sizeof(cbs));
    cbs.cls = st;
    cbs.audio_process = cb_audio_process;
    cbs.video_process = cb_video_process;
    cbs.conn_reset = cb_conn_reset;
    cbs.video_reset = cb_video_reset;
    cbs.on_video_play = cb_on_video_play;
    cbs.on_video_stop = cb_on_video_stop;
    cbs.on_video_scrub = cb_on_video_scrub;
    cbs.on_video_rate = cb_on_video_rate;
    cbs.on_video_acquire_playback_info = cb_on_video_acquire_playback_info;
    cbs.on_video_playlist_remove = cb_on_video_playlist_remove;
    cbs.audio_set_client_volume = cb_audio_set_client_volume;
    cbs.audio_set_volume = cb_audio_set_volume;

    raop_t *raop = raop_init(&cbs);
    CHECK(raop != NULL);
    raop_set_log_callback(raop, cb_log, st);
    raop_set_log_level(raop, LOGGER_INFO);
    raop_set_plist(raop, "hls", 1);

    if (g_keyfile_path[0] == '\0') {
        snprintf(g_keyfile_path, sizeof(g_keyfile_path), "/tmp/quack-uxplay-proto-key-%ld", (long) getpid());
    }
    char test_device_id[18];
    snprintf(test_device_id, sizeof(test_device_id), "%02x:%02x:%02x:%02x:%02x:%02x",
             0x02, 0x00, 0x00, 0x00, 0x00, 0x01);
    int init_rc = raop_init2(raop, nohold, test_device_id, g_keyfile_path);
    CHECK(init_rc == 0);

    static const char hw[6] = { 0x00, 0x11, 0x22, 0x33, 0x44, 0x55 };
    int dnssd_err = 0;
    dnssd_t *dnssd = dnssd_init("QuackTest", 9, hw, 6, &dnssd_err, 0);
    CHECK(dnssd != NULL && dnssd_err == 0);
    raop_set_dnssd(raop, dnssd);
    return raop;
}

static void destroy_test_raop(raop_t *raop) {
    if (!raop) {
        return;
    }
    dnssd_t *dnssd = raop->dnssd;
    raop_destroy(raop);
    dnssd_destroy(dnssd);
}

static void send_all(int fd, const void *buf, size_t len) {
    const char *p = (const char *) buf;
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, p + sent, len - sent, 0);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        CHECK(n > 0);
        sent += (size_t) n;
    }
}

static int tcp_connect_loopback(unsigned short port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(fd >= 0);
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    CHECK(inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr) == 1);
    CHECK(connect(fd, (struct sockaddr *) &addr, sizeof(addr)) == 0);
    return fd;
}

static int read_http_message(int fd, char *out, size_t cap, int timeout_ms, size_t *out_hdr_len, int *out_content_len) {
    size_t total = 0;
    size_t hdr_end = 0;
    int content_len = -1;
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    int64_t start_ms = (int64_t) start.tv_sec * 1000 + start.tv_nsec / 1000000;

    while (total + 1 < cap) {
        if (hdr_end > 0 && content_len >= 0 && total >= hdr_end + (size_t) content_len) {
            break;
        }
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        int64_t elapsed = ((int64_t) now.tv_sec * 1000 + now.tv_nsec / 1000000) - start_ms;
        int rem = timeout_ms - (int) elapsed;
        if (rem <= 0) {
            break;
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, rem > 50 ? 50 : rem);
        if (pr < 0 && errno == EINTR) {
            continue;
        }
        if (pr <= 0) {
            continue;
        }
        ssize_t n = recv(fd, out + total, cap - 1 - total, 0);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            break;
        }
        total += (size_t) n;
        out[total] = '\0';
        if (hdr_end == 0) {
            char *sep = strstr(out, "\r\n\r\n");
            if (sep) {
                hdr_end = (size_t) (sep - out) + 4U;
                content_len = 0;
                char *cl = strstr(out, "Content-Length:");
                if (!cl) {
                    cl = strstr(out, "content-length:");
                }
                if (cl && cl < sep) {
                    content_len = atoi(cl + 15);
                }
                if (total >= hdr_end + (size_t) content_len) {
                    break;
                }
            }
        }
    }
    out[total] = '\0';
    if (out_hdr_len) {
        *out_hdr_len = hdr_end;
    }
    if (out_content_len) {
        *out_content_len = content_len;
    }
    return (int) total;
}

static bool socket_becomes_closed(int fd, int timeout_ms) {
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    int64_t start_ms = (int64_t) start.tv_sec * 1000 + start.tv_nsec / 1000000;
    for (;;) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        int64_t elapsed = ((int64_t) now.tv_sec * 1000 + now.tv_nsec / 1000000) - start_ms;
        int rem = timeout_ms - (int) elapsed;
        if (rem <= 0) {
            return false;
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN | POLLHUP | POLLERR, .revents = 0 };
        int pr = poll(&pfd, 1, rem > 50 ? 50 : rem);
        if (pr < 0 && errno == EINTR) {
            continue;
        }
        if (pr > 0) {
            char tmp[64];
            ssize_t n = recv(fd, tmp, sizeof(tmp), MSG_DONTWAIT);
            if (n == 0) {
                return true;
            }
            if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                return true;
            }
            if (pfd.revents & (POLLHUP | POLLERR)) {
                return true;
            }
        }
    }
}

static int parse_fcup_request_id(const char *msg, int msg_len) {
    CHECK(msg != NULL && msg_len > 0);
    const char *needle = "<key>FCUP_Response_RequestID</key>";
    const char *p = strstr(msg, needle);
    CHECK(p != NULL);
    const char *int_tag = strstr(p, "<integer>");
    CHECK(int_tag != NULL);
    return atoi(int_tag + 9);
}

static void send_http_request(int fd, const char *method, const char *path,
                              const char *extra_headers, const char *body, int body_len) {
    char hdr[2048];
    int n = snprintf(hdr, sizeof(hdr),
                     "%s %s HTTP/1.1\r\n"
                     "Host: media.example:7000\r\n"
                     "%s"
                     "Content-Length: %d\r\n"
                     "\r\n",
                     method, path, extra_headers ? extra_headers : "", body_len);
    CHECK(n > 0 && (size_t) n < sizeof(hdr));
    send_all(fd, hdr, (size_t) n);
    if (body && body_len > 0) {
        send_all(fd, body, (size_t) body_len);
    }
}

static void send_rtsp_request(int fd, const char *method, const char *path,
                              const char *extra_headers, const char *body, int body_len) {
    char hdr[2048];
    int n = snprintf(hdr, sizeof(hdr),
                     "%s %s RTSP/1.0\r\n"
                     "CSeq: 1\r\n"
                     "%s"
                     "Content-Length: %d\r\n"
                     "\r\n",
                     method, path, extra_headers ? extra_headers : "", body_len);
    CHECK(n > 0 && (size_t) n < sizeof(hdr));
    send_all(fd, hdr, (size_t) n);
    if (body && body_len > 0) {
        send_all(fd, body, (size_t) body_len);
    }
}

static void build_play_bplist(const char *uuid, const char *content_loc, const char *proc_name,
                              bool include_start, double start_pos,
                              char **out_bin, int *out_len) {
    plist_t root = plist_new_dict();
    plist_dict_set_item(root, "uuid", plist_new_string(uuid));
    if (content_loc) {
        plist_dict_set_item(root, "Content-Location", plist_new_string(content_loc));
    }
    if (proc_name) {
        plist_dict_set_item(root, "clientProcName", plist_new_string(proc_name));
    }
    if (include_start) {
        plist_dict_set_item(root, "Start-Position-Seconds", plist_new_real(start_pos));
    }
    uint32_t len = 0;
    plist_to_bin(root, out_bin, &len);
    plist_free(root);
    CHECK(*out_bin != NULL && len > 0);
    *out_len = (int) len;
}

static void build_fcup_response_bplist(int req_id, const char *url, const char *playlist_body,
                                       int playlist_len, int status_code,
                                       char **out_bin, int *out_len) {
    plist_t root = plist_new_dict();
    plist_dict_set_item(root, "type", plist_new_string("unhandledURLResponse"));
    plist_t params = plist_new_dict();
    plist_dict_set_item(params, "FCUP_Response_RequestID", plist_new_uint((uint64_t) req_id));
    plist_dict_set_item(params, "FCUP_Response_StatusCode", plist_new_uint((uint64_t) status_code));
    plist_dict_set_item(params, "FCUP_Response_URL", plist_new_string(url));
    plist_dict_set_item(params, "FCUP_Response_Data", plist_new_data(playlist_body, (uint64_t) playlist_len));
    plist_dict_set_item(root, "params", params);
    uint32_t len = 0;
    plist_to_bin(root, out_bin, &len);
    plist_free(root);
    CHECK(*out_bin != NULL && len > 0);
    *out_len = (int) len;
}

static void build_playlist_action_bplist(const char *type, const char *item_uuid, const char *content_loc,
                                         char **out_bin, int *out_len) {
    plist_t root = plist_new_dict();
    plist_dict_set_item(root, "type", plist_new_string(type));
    plist_t params = plist_new_dict();
    plist_t item = plist_new_dict();
    plist_dict_set_item(item, "uuid", plist_new_string(item_uuid));
    if (content_loc) {
        plist_dict_set_item(item, "Content-Location", plist_new_string(content_loc));
    }
    plist_dict_set_item(params, "item", item);
    plist_dict_set_item(root, "params", params);
    uint32_t len = 0;
    plist_to_bin(root, out_bin, &len);
    plist_free(root);
    CHECK(*out_bin != NULL && len > 0);
    *out_len = (int) len;
}

static void open_ptth_channel(unsigned short port, const char *sid, int *out_fd) {
    int fd = tcp_connect_loopback(port);
    char hdrs[256];
    snprintf(hdrs, sizeof(hdrs),
             "Upgrade: PTTH/1.0\r\nConnection: Upgrade\r\nX-Apple-Purpose: event\r\nX-Apple-Session-ID: %s\r\n", sid);
    send_http_request(fd, "POST", "/reverse", hdrs, NULL, 0);
    char resp[2048];
    int n = read_http_message(fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "101 Switching Protocols") != NULL);
    *out_fd = fd;
}

static void drive_play_over_loopback(int ctrl_fd, int ptth_fd,
                                     const char *sid, const char *item_uuid,
                                     const char *master_url, const char *media_url) {
    char hdrs[256];
    snprintf(hdrs, sizeof(hdrs),
             "Content-Type: application/x-apple-binary-plist\r\nX-Apple-Session-ID: %s\r\n", sid);

    char *play_bin = NULL;
    int play_len = 0;
    build_play_bplist(item_uuid, master_url, "YouTube", true, 5.0, &play_bin, &play_len);
    send_http_request(ctrl_fd, "POST", "/play", hdrs, play_bin, play_len);
    plist_mem_free(play_bin);

    char resp[8192];
    int n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    /* Read FCUP master request from PTTH channel */
    char fcup_req[8192];
    int rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0 && strstr(fcup_req, "POST /event HTTP/1.1") != NULL);
    int req_id1 = parse_fcup_request_id(fcup_req, rn);

    char master_body[1024];
    int mlen = snprintf(master_body, sizeof(master_body),
                        "#EXTM3U\n"
                        "#EXT-X-STREAM-INF:BANDWIDTH=800000\n"
                        "%s\n",
                        media_url);
    CHECK(mlen > 0);
    char *act1 = NULL;
    int act1_len = 0;
    build_fcup_response_bplist(req_id1, master_url, master_body, mlen, 200, &act1, &act1_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs, act1, act1_len);
    plist_mem_free(act1);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    /* Read FCUP media playlist request from PTTH channel */
    rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0 && strstr(fcup_req, "POST /event HTTP/1.1") != NULL);
    int req_id2 = parse_fcup_request_id(fcup_req, rn);

    const char *media_body =
        "#EXTM3U\n"
        "#EXT-X-TARGETDURATION:10\n"
        "#EXTINF:100.0,\n"
        "https://media.example/v1/seg0.ts\n"
        "#EXT-X-ENDLIST\n";
    char *act2 = NULL;
    int act2_len = 0;
    build_fcup_response_bplist(req_id2, media_url, media_body, (int) strlen(media_body), 200, &act2, &act2_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs, act2, act2_len);
    plist_mem_free(act2);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
}

/* Suite 1 & 2 & 3 & 8: Live TCP loopback protocol, displaced PTTH retirement,
 * /stop current_video=-1, GET /playback-info post-playlistRemove, and allocator parity. */
static void test_loopback_lifecycle_and_takeover(void) {
    test_cb_state_t st;
    raop_t *raop = create_test_raop(&st, 1);
    unsigned short port = 0;
    CHECK(raop_start_httpd(raop, &port) == 1);
    CHECK(port > 0);
    raop_set_port(raop, port);

    const char *sid_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
    const char *sid_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2";
    const char *sid_c = "cccccccc-cccc-4ccc-8ccc-ccccccccccc3";
    const char *item_a = "11111111-1111-4111-8111-111111111111";
    const char *item_b = "22222222-2222-4222-8222-222222222222";
    const char *master_a = "https://media.example/a/master.m3u8";
    const char *media_a = "https://media.example/a/v1.m3u8";
    const char *master_b = "https://media.example/b/master.m3u8";
    const char *media_b = "https://media.example/b/v1.m3u8";

    /* Connect A and verify /server-info XML allocator parity */
    int ctrl_a = tcp_connect_loopback(port);
    send_http_request(ctrl_a, "GET", "/server-info", NULL, NULL, 0);
    char resp[8192];
    int n = read_http_message(ctrl_a, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "<plist") != NULL);

    int ptth_a = -1;
    open_ptth_channel(port, sid_a, &ptth_a);
    drive_play_over_loopback(ctrl_a, ptth_a, sid_a, item_a, master_a, media_a);
    CHECK(st.video_play_calls == 1);

    /* Connect standby C BEFORE B takes over (tests 3-client race: displaced A must retire, C preserved) */
    int ptth_c = -1;
    open_ptth_channel(port, sid_c, &ptth_c);

    /* Client B connects and starts HLS -> must displace A and retire PTTH_A while keeping PTTH_C */
    int ctrl_b = tcp_connect_loopback(port);
    int ptth_b = -1;
    open_ptth_channel(port, sid_b, &ptth_b);
    drive_play_over_loopback(ctrl_b, ptth_b, sid_b, item_b, master_b, media_b);
    CHECK(st.video_play_calls == 2);

    /* Force httpd select loop tick if needed and confirm PTTH_A closed while PTTH_C stayed open */
    CHECK(socket_becomes_closed(ptth_a, 2000));
    {
        struct pollfd pfd_c = { .fd = ptth_c, .events = POLLIN | POLLHUP | POLLERR, .revents = 0 };
        int pr = poll(&pfd_c, 1, 50);
        if (pr > 0) {
            char probe;
            ssize_t pn = recv(ptth_c, &probe, 1, MSG_PEEK | MSG_DONTWAIT);
            CHECK(pn != 0);
        }
    }

    /* Displaced client A attempts cached UUID-only /play -> must fail with 400 and NOT reclaim session */
    {
        char hdrs_a[256];
        snprintf(hdrs_a, sizeof(hdrs_a),
                 "Content-Type: application/x-apple-binary-plist\r\nX-Apple-Session-ID: %s\r\n", sid_a);
        char *replay_a = NULL;
        int replay_a_len = 0;
        build_play_bplist(item_a, NULL, NULL, false, 0.0, &replay_a, &replay_a_len);
        send_http_request(ctrl_a, "POST", "/play", hdrs_a, replay_a, replay_a_len);
        plist_mem_free(replay_a);
        n = read_http_message(ctrl_a, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "400 Bad Request") != NULL);
        CHECK(st.video_play_calls == 2);
        CHECK(strcmp(raop->active_hls_session_id, sid_b) == 0);
    }

    /* Active GET /master.m3u8 + GET /playback-info + PUT /setProperty?actionAtItemEnd */
    {
        char hls_req[256];
        snprintf(hls_req, sizeof(hls_req), "GET /master.m3u8 HTTP/1.1\r\nHost: 127.0.0.1:%u\r\n\r\n", port);
        send_all(ctrl_b, hls_req, strlen(hls_req));
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "#EXTM3U") != NULL);

        char hdrs_b[256];
        snprintf(hdrs_b, sizeof(hdrs_b), "X-Apple-Session-ID: %s\r\n", sid_b);
        send_http_request(ctrl_b, "GET", "/playback-info", hdrs_b, NULL, 0);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "<key>duration</key>") != NULL);
        CHECK(st.acquire_info_calls == 1);

        send_http_request(ctrl_b, "PUT", "/setProperty?actionAtItemEnd", hdrs_b, NULL, 0);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "<key>errorCode</key>") != NULL);
    }

    /* Fix 3: playlistRemove clears current_video; GET /playback-info must stay idle (0 acquire, 0 reset) */
    {
        char hdrs_b[256];
        snprintf(hdrs_b, sizeof(hdrs_b),
                 "Content-Type: application/x-apple-binary-plist\r\nX-Apple-Session-ID: %s\r\n", sid_b);
        char *rem = NULL;
        int rem_len = 0;
        build_playlist_action_bplist("playlistRemove", item_b, NULL, &rem, &rem_len);
        send_http_request(ctrl_b, "POST", "/action", hdrs_b, rem, rem_len);
        plist_mem_free(rem);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
        CHECK(st.playlist_remove_calls == 1);

        st.acquire_duration = -1.0;
        char hdrs_sid[128];
        snprintf(hdrs_sid, sizeof(hdrs_sid), "X-Apple-Session-ID: %s\r\n", sid_b);
        size_t hdr_len = 0;
        int clen = -1;
        send_http_request(ctrl_b, "GET", "/playback-info", hdrs_sid, NULL, 0);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, &hdr_len, &clen);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL && clen == 0);
        CHECK(st.acquire_info_calls == 1);
        CHECK(st.video_reset_calls == 0);
    }

    /* Fix 2: Replay cached B then POST /stop -> current_video = -1 and GET /master.m3u8 -> 404 */
    {
        char hdrs_b[256];
        snprintf(hdrs_b, sizeof(hdrs_b),
                 "Content-Type: application/x-apple-binary-plist\r\nX-Apple-Session-ID: %s\r\n", sid_b);
        char *replay_b = NULL;
        int replay_b_len = 0;
        build_play_bplist(item_b, NULL, NULL, false, 0.0, &replay_b, &replay_b_len);
        send_http_request(ctrl_b, "POST", "/play", hdrs_b, replay_b, replay_b_len);
        plist_mem_free(replay_b);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
        CHECK(st.video_play_calls == 3);
        CHECK(st.last_play_pos == 43.25f);

        char hdrs_sid[128];
        snprintf(hdrs_sid, sizeof(hdrs_sid), "X-Apple-Session-ID: %s\r\n", sid_b);
        send_http_request(ctrl_b, "POST", "/stop", hdrs_sid, NULL, 0);
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
        CHECK(st.video_stop_calls == 1);
        CHECK(raop->current_video == -1);

        char hls_req[256];
        snprintf(hls_req, sizeof(hls_req), "GET /master.m3u8 HTTP/1.1\r\nHost: 127.0.0.1:%u\r\n\r\n", port);
        send_all(ctrl_b, hls_req, strlen(hls_req));
        n = read_http_message(ctrl_b, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "404 Not Found") != NULL);
    }

    close(ctrl_a);
    close(ptth_a);
    close(ctrl_b);
    close(ptth_b);
    close(ptth_c);
    raop_stop_httpd(raop);
    CHECK(st.null_log_count == 0);
    destroy_test_raop(raop);
    printf("loopback_lifecycle_and_takeover: PASS\n");
}

static void invoke_conn_request(raop_conn_t *conn, const char *raw_http,
                                const void *body, int body_len, http_response_t **out_resp) {
    http_request_t *req = http_request_init();
    CHECK(req != NULL);
    http_request_add_data(req, raw_http, (int) strlen(raw_http));
    if (body && body_len > 0) {
        http_request_add_data(req, (const char *) body, body_len);
    }
    CHECK(http_request_is_complete(req));
    *out_resp = NULL;
    conn_request(conn, req, out_resp);
    CHECK(*out_resp != NULL);
    http_request_destroy(req);
}

/* Suite 4 & 5 & 6: Standby takeover single volume emit, raop_begin_mirror_gen,
 * selectedMediaArray empty strings, raop_handler_info, and incomplete slot sweep. */
static void test_standby_volume_mirror_lang_and_slots(void) {
    test_cb_state_t st;
    raop_t *raop = create_test_raop(&st, 1);
    unsigned short port = 0;
    CHECK(raop_start_httpd(raop, &port) == 1);
    CHECK(port > 0);
    raop_set_port(raop, port);

    /* Establish two real CONNECTION_TYPE_RAOP connections (active A, standby B) via RTSP GET /info */
    int raop_a_fd = tcp_connect_loopback(port);
    int raop_b_fd = tcp_connect_loopback(port);
    {
        plist_t q = plist_new_dict();
        plist_t qa = plist_new_array();
        plist_array_append_item(qa, plist_new_string("txtAirPlay"));
        plist_dict_set_item(q, "qualifier", qa);
        char *qbin = NULL;
        uint32_t qlen = 0;
        plist_to_bin(q, &qbin, &qlen);
        plist_free(q);
        CHECK(qbin != NULL);

        const char *rtsp_hdrs = "Content-Type: application/x-apple-binary-plist\r\n";
        char rbuf[4096];
        send_rtsp_request(raop_a_fd, "GET", "/info", rtsp_hdrs, qbin, (int) qlen);
        int rn = read_http_message(raop_a_fd, rbuf, sizeof(rbuf), 2000, NULL, NULL);
        CHECK(rn > 0 && strstr(rbuf, "200 OK") != NULL);

        send_rtsp_request(raop_b_fd, "GET", "/info", rtsp_hdrs, qbin, (int) qlen);
        rn = read_http_message(raop_b_fd, rbuf, sizeof(rbuf), 2000, NULL, NULL);
        CHECK(rn > 0 && strstr(rbuf, "200 OK") != NULL);
        plist_mem_free(qbin);
    }

    raop_conn_t *raop_conn_b = (raop_conn_t *) httpd_get_connection_by_type(raop->httpd, CONNECTION_TYPE_RAOP, 2);
    CHECK(raop_conn_b != NULL);
    raop_conn_b->pending_takeover = true;
    raop_conn_b->pending_has_volume = true;
    raop_conn_b->pending_volume = -14.5f;
    raop_conn_b->pending_has_device_id = true;
    snprintf(raop_conn_b->pending_device_id, sizeof(raop_conn_b->pending_device_id), "AABBCCDDEEFF");
    snprintf(raop_conn_b->client_name, sizeof(raop_conn_b->client_name), "StandbyPhone");

    unsigned char local_ip[4] = { 192, 0, 2, 1 };
    unsigned char peer_b[4] = { 127, 0, 0, 1 };
    const char *sid_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb9";
    raop_conn_t *http_b = (raop_conn_t *) conn_init(raop, local_ip, 4, peer_b, 4, 0);
    CHECK(http_b != NULL);

    /* Populate one ready cached video at slot 0 and one incomplete slot at slot 2 */
    const char *uuid0 = "11111111-1111-4111-8111-111111111110";
    const char *uuid2 = "22222222-2222-4222-8222-222222222220";
    raop->airplay_video[0] = airplay_video_init(raop, port, "en");
    CHECK(raop->airplay_video[0] != NULL);
    set_playback_uuid(raop->airplay_video[0], uuid0, strlen(uuid0));
    set_playback_location(raop->airplay_video[0], "http://127.0.0.1:7000/master.m3u8", 32);
    set_start_position_seconds(raop->airplay_video[0], 10.0f);
    raop->airplay_video_ready[0] = true;

    raop->airplay_video[2] = airplay_video_init(raop, port, "en");
    CHECK(raop->airplay_video[2] != NULL);
    set_playback_uuid(raop->airplay_video[2], uuid2, strlen(uuid2));
    set_playback_location(raop->airplay_video[2], "http://127.0.0.1:7000/master.m3u8", 32);
    raop->airplay_video_ready[2] = false;

    /* 1. Launch cached slot 0 promoting standby raop_conn_b: must emit pending volume once,
     * consume it, and sweep incomplete slot 2. */
    CHECK(raop_launch_cached_hls_video(raop, http_b, sid_b, 0, false, 0.0f));
    CHECK(st.video_play_calls == 1);
    CHECK(st.set_volume_calls == 1);
    CHECK(st.last_volume == -14.5f);
    CHECK(!raop_conn_b->pending_has_volume);
    CHECK(raop->airplay_video[2] == NULL);
    CHECK(raop->current_video == 0);

    /* Second launch on same promoted connection must NOT re-emit consumed volume */
    CHECK(raop_launch_cached_hls_video(raop, http_b, sid_b, 0, false, 0.0f));
    CHECK(st.set_volume_calls == 1);

    /* 2. selectedMediaArray with empty strings ("", code), (name, ""), ("", "") must not crash or pass NULL %s */
    {
        const char *cases[3][2] = {
            { "", "es" },
            { "Spanish", "" },
            { "", "" }
        };
        for (int ci = 0; ci < 3; ci++) {
            plist_t root = plist_new_dict();
            plist_t val = plist_new_array();
            plist_t entry = plist_new_dict();
            plist_dict_set_item(entry, "MediaSelectionOptionsName", plist_new_string(cases[ci][0]));
            plist_dict_set_item(entry, "MediaSelectionOptionsUnicodeLanguageIdentifier", plist_new_string(cases[ci][1]));
            plist_array_append_item(val, entry);
            plist_dict_set_item(root, "value", val);
            char *pbin = NULL;
            uint32_t plen = 0;
            plist_to_bin(root, &pbin, &plen);
            plist_free(root);
            CHECK(pbin != NULL);
            char raw[512];
            snprintf(raw, sizeof(raw),
                     "PUT /setProperty?selectedMediaArray HTTP/1.1\r\n"
                     "Host: media.example:7000\r\n"
                     "X-Apple-Session-ID: %s\r\n"
                     "Content-Type: application/x-apple-binary-plist\r\n"
                     "Content-Length: %u\r\n\r\n", sid_b, plen);
            http_response_t *r = NULL;
            invoke_conn_request(http_b, raw, pbin, (int) plen, &r);
            plist_mem_free(pbin);
            http_response_destroy(r);
            CHECK(st.null_log_count == 0);
        }
        /* Valid entry updates language cleanly */
        plist_t root = plist_new_dict();
        plist_t val = plist_new_array();
        plist_t entry = plist_new_dict();
        plist_dict_set_item(entry, "MediaSelectionOptionsName", plist_new_string("English"));
        plist_dict_set_item(entry, "MediaSelectionOptionsUnicodeLanguageIdentifier", plist_new_string("en"));
        plist_array_append_item(val, entry);
        plist_dict_set_item(root, "value", val);
        char *pbin = NULL;
        uint32_t plen = 0;
        plist_to_bin(root, &pbin, &plen);
        plist_free(root);
        CHECK(pbin != NULL);
        char raw[512];
        snprintf(raw, sizeof(raw),
                 "PUT /setProperty?selectedMediaArray HTTP/1.1\r\n"
                 "Host: media.example:7000\r\n"
                 "X-Apple-Session-ID: %s\r\n"
                 "Content-Type: application/x-apple-binary-plist\r\n"
                 "Content-Length: %u\r\n\r\n", sid_b, plen);
        http_response_t *r = NULL;
        invoke_conn_request(http_b, raw, pbin, (int) plen, &r);
        plist_mem_free(pbin);
        http_response_destroy(r);
        CHECK(strcmp(get_language_code(raop->airplay_video[0]), "en") == 0);
        CHECK(strcmp(get_language_name(raop->airplay_video[0]), "English") == 0);
        CHECK(st.null_log_count == 0);
    }

    /* 3. raop_begin_mirror_gen clears current_video = -1 while keeping ready cached slot 0 intact,
     * allowing conn_reset(2) on idle failed POST /play AND later cached replay. */
    CHECK(raop_begin_mirror_gen(raop) > 0);
    CHECK(raop->current_video == -1);
    CHECK(raop->airplay_video[0] != NULL && raop->airplay_video_ready[0]);
    raop_invalidate_mirror_gen(raop);
    {
        /* GET /master.m3u8 must 404 after mirror_gen cleared current_video */
        char hls_hdr[256];
        snprintf(hls_hdr, sizeof(hls_hdr), "GET /master.m3u8 HTTP/1.1\r\nHost: 127.0.0.1:%u\r\n\r\n", port);
        raop_conn_t *hls_c = (raop_conn_t *) conn_init(raop, local_ip, 4, peer_b, 4, 0);
        CHECK(hls_c != NULL);
        http_response_t *hr = NULL;
        invoke_conn_request(hls_c, hls_hdr, NULL, 0, &hr);
        int hlen = 0;
        const char *hdata = http_response_get_data(hr, &hlen);
        CHECK(hdata != NULL && strstr(hdata, "404 Not Found") != NULL);
        http_response_destroy(hr);
        conn_destroy(hls_c);
    }
    {
        /* Invalid Content-Location hits play_error:, triggering conn_reset(2) because current_video == -1 */
        char *play_bin = NULL;
        int play_len = 0;
        build_play_bplist(uuid0, "https://media.example/notmaster.m3u8", "YouTube", false, 0.0, &play_bin, &play_len);
        char raw[512];
        snprintf(raw, sizeof(raw),
                 "POST /play HTTP/1.1\r\n"
                 "Host: media.example:7000\r\n"
                 "X-Apple-Session-ID: %s\r\n"
                 "Content-Type: application/x-apple-binary-plist\r\n"
                 "Content-Length: %d\r\n\r\n", sid_b, play_len);
        int prev_resets = st.conn_reset_calls;
        http_response_t *r = NULL;
        invoke_conn_request(http_b, raw, play_bin, play_len, &r);
        plist_mem_free(play_bin);
        http_response_destroy(r);
        CHECK(st.conn_reset_calls == prev_resets + 1);
    }

    /* 4. Test unhandledURLResponse incomplete slot sweep by setting incomplete slot 3 */
    {
        const char *uuid3 = "33333333-3333-4333-8333-333333333330";
        raop->airplay_video[3] = airplay_video_init(raop, port, "en");
        CHECK(raop->airplay_video[3] != NULL);
        set_playback_uuid(raop->airplay_video[3], uuid3, strlen(uuid3));
        raop->airplay_video_ready[3] = false;

        airplay_video_t *staged = airplay_video_init(raop, port, "en");
        CHECK(staged != NULL);
        const char *sid_s = "dddddddd-dddd-4ddd-8ddd-ddddddddddd4";
        const char *uuid_s = "44444444-4444-4444-8444-444444444444";
        set_apple_session_id(staged, sid_s, strlen(sid_s));
        set_playback_uuid(staged, uuid_s, strlen(uuid_s));
        set_playback_location(staged, "http://127.0.0.1:7000/master.m3u8", 32);
        set_uri_prefix(staged, "https://media.example/s", strlen("https://media.example/s"));
        char *mcopy = strdup("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nhttp://127.0.0.1:7000/s/v1.m3u8\n");
        store_master_playlist(staged, mcopy);
        char *uris[1] = { strdup("https://media.example/s/v1.m3u8") };
        CHECK(uris[0] != NULL);
        CHECK(create_media_data_store(staged, uris, 1) == 0);
        set_next_media_uri_id(staged, 1);

        MUTEX_LOCK(raop->video_mutex);
        raop->pending_airplay_video = staged;
        raop->pending_fcup_request_id = 77U;
        raop->pending_video_gen = 99ULL;
        snprintf(raop->pending_hls_session_id, sizeof(raop->pending_hls_session_id), "%s", sid_s);
        memcpy(raop->pending_hls_remote, peer_b, 4);
        raop->pending_hls_remotelen = 4;
        raop->pending_hls_zone_id = 0;
        raop->has_pending_hls_remote = true;
        raop->pending_stale_incomplete_id = -1;
        MUTEX_UNLOCK(raop->video_mutex);

        const char *media_body =
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:120.0,\nhttps://media.example/s/0.ts\n#EXT-X-ENDLIST\n";
        char *act = NULL;
        int act_len = 0;
        build_fcup_response_bplist(77, "https://media.example/s/v1.m3u8",
                                   media_body, (int) strlen(media_body), 200, &act, &act_len);
        char raw[512];
        snprintf(raw, sizeof(raw),
                 "POST /action HTTP/1.1\r\n"
                 "Host: media.example:7000\r\n"
                 "X-Apple-Session-ID: %s\r\n"
                 "Content-Type: application/x-apple-binary-plist\r\n"
                 "Content-Length: %d\r\n\r\n", sid_s, act_len);
        raop_conn_t *http_s = (raop_conn_t *) conn_init(raop, local_ip, 4, peer_b, 4, 0);
        CHECK(http_s != NULL);
        http_response_t *r = NULL;
        invoke_conn_request(http_s, raw, act, act_len, &r);
        plist_mem_free(act);
        http_response_destroy(r);
        conn_destroy(http_s);
        CHECK(raop->airplay_video[3] == NULL);
        CHECK(raop->current_video >= 0);
        CHECK(raop->airplay_video_ready[raop->current_video]);
    }

    close(raop_a_fd);
    close(raop_b_fd);
    raop_stop_httpd(raop);
    conn_destroy(http_b);
    destroy_test_raop(raop);
    printf("standby_volume_mirror_lang_and_slots: PASS\n");
}

/* Suite 7: RFC 3986 URI acceptance/rejection + strict binary-plist 0x50/0x60 + create_fcup_request */
static void test_uri_and_bplist_and_fcup(void) {
    static const struct {
        const char *uri;
        bool want_master;
    } uri_cases[] = {
        { "https://media.example/v1/master.m3u8", true },
        { "http://192.0.2.1:8080/a/b/master.m3u8?tok=1#frag", true },
        { "http://[2001:db8::1]:8443/master.m3u8", true },
        { "https://[::ffff:192.0.2.1]/hls/master.m3u8", true },
        { "https://[1:2:3:4:5:6:192.0.2.1]/hls/master.m3u8", true },
        { "http://[v1.test]/hls/master.m3u8", true },
        { "https://user%20name@media.example/p/master.m3u8", true },
        { "https://media.example/notmaster.m3u8", false },
        { "https://media.example/master.m3u8/extra", false },
        { ":/media.example/master.m3u8", false },
        { "123://media.example/master.m3u8", false },
        { "http://[::ffff:999.0.0.1]/master.m3u8", false },
        { "https://[v]/master.m3u8", false },
        { "https://[::1::2]/master.m3u8", false },
        { "https://[dead:beef::1:2:3:4:5:6]/master.m3u8", false },
        { "https://media.example/bad space/master.m3u8", false },
        { "https://media.example/%ZZ/master.m3u8", false },
        { "https://media.example:abc/master.m3u8", false },
    };
    for (size_t i = 0; i < sizeof(uri_cases) / sizeof(uri_cases[0]); i++) {
        bool got = raop_is_valid_hls_content_location(uri_cases[i].uri);
        if (got != uri_cases[i].want_master) {
            fprintf(stderr, "URI case %zu (%s): got=%d want=%d\n",
                    i, uri_cases[i].uri, (int) got, (int) uri_cases[i].want_master);
            exit(1);
        }
    }

    /* Defensive s >= end directly */
    const char dummy = 'v';
    CHECK(!raop_is_valid_ipvfuture(&dummy, &dummy));
    CHECK(!raop_is_valid_ipvfuture(&dummy + 1, &dummy));
    CHECK(!raop_is_valid_ipv6_literal(&dummy, &dummy));
    CHECK(!raop_is_valid_ipv6_literal(&dummy + 1, &dummy));

    /* Strict bplist00: craft valid dict {"k": "ok"}, then mutate string to contain embedded NUL */
    {
        plist_t root = plist_new_dict();
        plist_dict_set_item(root, "type", plist_new_string("playlistAdd"));
        char *bin = NULL;
        uint32_t blen = 0;
        plist_to_bin(root, &bin, &blen);
        plist_free(root);
        CHECK(bin != NULL && blen >= 40);
        CHECK(raop_bplist_strings_valid((const uint8_t *) bin, (size_t) blen));

        uint8_t *mut = (uint8_t *) malloc(blen);
        CHECK(mut != NULL);
        memcpy(mut, bin, blen);
        plist_mem_free(bin);
        /* Inject embedded NUL into 'playlistAdd' */
        for (size_t k = 8; k + 11 < blen - 32; k++) {
            if (memcmp(mut + k, "playlistAdd", 11) == 0) {
                mut[k + 4] = '\0';
                break;
            }
        }
        CHECK(!raop_bplist_strings_valid(mut, (size_t) blen));
        plist_t parsed = NULL;
        CHECK(!raop_plist_from_bin_strict((const char *) mut, (int) blen, &parsed));
        CHECK(parsed == NULL);
        free(mut);
    }

    /* Craft a minimal bplist00 containing a 0x62 UTF-16BE string with lone surrogate 0xD800 + 'A' (0x0041) */
    {
        static const uint8_t bad_utf16_bplist[] = {
            'b', 'p', 'l', 'i', 's', 't', '0', '0',
            0x62, 0xD8, 0x00, 0x00, 0x41, /* obj 0: 2 UTF-16BE chars (lone surrogate) */
            8,                            /* offset table (1 byte per offset) */
            0, 0, 0, 0, 0, 0, 1, 1,       /* pad(6), offset_size=1, ref_size=1 */
            0, 0, 0, 0, 0, 0, 0, 1,       /* num_objects = 1 */
            0, 0, 0, 0, 0, 0, 0, 0,       /* root_object = 0 */
            0, 0, 0, 0, 0, 0, 0, 13       /* offset_table_offset = 13 */
        };
        CHECK(!raop_bplist_strings_valid(bad_utf16_bplist, sizeof(bad_utf16_bplist)));
    }

    /* create_fcup_request freed with plist_mem_free leaves open_serialized == 0 and wrong_frees == 0 */
    {
        int xlen = 0;
        char *xml = create_fcup_request("https://media.example/v1/master.m3u8", 42,
                                        "11111111-1111-4111-8111-111111111111", &xlen);
        CHECK(xml != NULL && xlen > 0);
        plist_mem_free(xml);
    }

    printf("uri_and_bplist_and_fcup: PASS\n");
}

/* Suite 8: Real iOS YouTube mlhls:// flow: FCUP_Response_StatusCode=0,
 * staging-time PUT /setProperty (reverseEndTime/forwardEndTime/selectedMediaArray),
 * and rejection of real HTTP error codes (404) or status=0 with invalid playlist data. */
static void test_ios_mlhls_status0_and_staging_properties(void) {
    test_cb_state_t st;
    raop_t *raop = create_test_raop(&st, 1);
    unsigned short port = 0;
    CHECK(raop_start_httpd(raop, &port) == 1);
    CHECK(port > 0);
    raop_set_port(raop, port);

    const char *sid = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee5";
    const char *item_ok = "55555555-5555-4555-8555-555555555555";
    const char *item_err = "66666666-6666-4666-8666-666666666666";
    const char *item_bad0 = "77777777-7777-4777-8777-777777777777";
    const char *master_url = "mlhls://localhost/master.m3u8";
    const char *audio_en_url = "mlhls://localhost/audio_en.m3u8";
    const char *audio_he_url = "mlhls://localhost/audio_he.m3u8";
    const char *video_url = "mlhls://localhost/video_137.m3u8";

    int ctrl_fd = tcp_connect_loopback(port);
    int ptth_fd = -1;
    open_ptth_channel(port, sid, &ptth_fd);

    char hdrs_bplist[256];
    char hdrs_sid[128];
    snprintf(hdrs_bplist, sizeof(hdrs_bplist),
             "Content-Type: application/x-apple-binary-plist\r\nX-Apple-Session-ID: %s\r\n", sid);
    snprintf(hdrs_sid, sizeof(hdrs_sid), "X-Apple-Session-ID: %s\r\n", sid);

    /* 1. Start YouTube mlhls:// play without Start-Position-Seconds */
    char *play_bin = NULL;
    int play_len = 0;
    build_play_bplist(item_ok, master_url, "YouTube", false, 0.0, &play_bin, &play_len);
    send_http_request(ctrl_fd, "POST", "/play", hdrs_bplist, play_bin, play_len);
    plist_mem_free(play_bin);
    char resp[8192];
    int n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    /* Read FCUP master request before answering */
    char fcup_req[8192];
    int rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0 && strstr(fcup_req, "POST /event HTTP/1.1") != NULL);
    int req_id1 = parse_fcup_request_id(fcup_req, rn);

    /* 2. During staging (before FCUP completes), iOS sends reverseEndTime/forwardEndTime/selectedMediaArray */
    send_http_request(ctrl_fd, "PUT", "/setProperty?reverseEndTime", hdrs_sid, NULL, 0);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "<key>errorCode</key>") != NULL);

    send_http_request(ctrl_fd, "PUT", "/setProperty?forwardEndTime", hdrs_sid, NULL, 0);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL && strstr(resp, "<key>errorCode</key>") != NULL);

    {
        plist_t root = plist_new_dict();
        plist_t val = plist_new_array();
        plist_t entry = plist_new_dict();
        plist_dict_set_item(entry, "MediaSelectionOptionsName", plist_new_string("Hebrew"));
        plist_dict_set_item(entry, "MediaSelectionOptionsUnicodeLanguageIdentifier", plist_new_string("he"));
        plist_array_append_item(val, entry);
        plist_dict_set_item(root, "value", val);
        char *pbin = NULL;
        uint32_t plen = 0;
        plist_to_bin(root, &pbin, &plen);
        plist_free(root);
        CHECK(pbin != NULL);
        send_http_request(ctrl_fd, "PUT", "/setProperty?selectedMediaArray", hdrs_bplist, pbin, (int) plen);
        plist_mem_free(pbin);
        n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
        CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
    }
    CHECK(st.hls_missing_log_count == 0);

    /* 3. Answer master playlist with FCUP_Response_StatusCode = 0 (real iOS mlhls:// behavior) */
    char master_body[2048];
    int mlen = snprintf(master_body, sizeof(master_body),
                        "#EXTM3U\n"
                        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",NAME=\"English\",DEFAULT=YES,LANGUAGE=\"en\",YT-EXT-AUDIO-CONTENT-ID=\"en.1\",URI=\"%s\"\n"
                        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",NAME=\"Hebrew\",DEFAULT=NO,LANGUAGE=\"he\",YT-EXT-AUDIO-CONTENT-ID=\"he.1\",URI=\"%s\"\n"
                        "#EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"a1\"\n"
                        "%s\n",
                        audio_en_url, audio_he_url, video_url);
    CHECK(mlen > 0);
    char *act1 = NULL;
    int act1_len = 0;
    build_fcup_response_bplist(req_id1, master_url, master_body, mlen, 0, &act1, &act1_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs_bplist, act1, act1_len);
    plist_mem_free(act1);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    /* Next FCUP request must fetch the selected Hebrew audio playlist (not English) */
    rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0 && strstr(fcup_req, "audio_he.m3u8") != NULL && strstr(fcup_req, "audio_en.m3u8") == NULL);
    int req_id2 = parse_fcup_request_id(fcup_req, rn);

    const char *media_body =
        "#EXTM3U\n"
        "#EXT-X-TARGETDURATION:10\n"
        "#EXTINF:100.0,\n"
        "https://media.example/v1/seg0.ts\n"
        "#EXT-X-ENDLIST\n";
    char *act2 = NULL;
    int act2_len = 0;
    build_fcup_response_bplist(req_id2, audio_he_url, media_body, (int) strlen(media_body), 0, &act2, &act2_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs_bplist, act2, act2_len);
    plist_mem_free(act2);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    /* Final FCUP request fetches the video media playlist with status=0 */
    rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0 && strstr(fcup_req, "video_137.m3u8") != NULL);
    int req_id3 = parse_fcup_request_id(fcup_req, rn);

    char *act3 = NULL;
    int act3_len = 0;
    build_fcup_response_bplist(req_id3, video_url, media_body, (int) strlen(media_body), 0, &act3, &act3_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs_bplist, act3, act3_len);
    plist_mem_free(act3);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);

    CHECK(st.video_play_calls == 1);
    CHECK(strstr(st.last_play_loc, "/master.m3u8") != NULL);

    /* Verify served /master.m3u8 contains Hebrew rendition and excluded English */
    char hls_req[256];
    snprintf(hls_req, sizeof(hls_req), "GET /master.m3u8 HTTP/1.1\r\nHost: 127.0.0.1:%u\r\n\r\n", port);
    send_all(ctrl_fd, hls_req, strlen(hls_req));
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
    CHECK(strstr(resp, "/audio_he.m3u8") != NULL && strstr(resp, "/audio_en.m3u8") == NULL);

    /* 4. Real HTTP 404 FCUP response must still be rejected */
    build_play_bplist(item_err, master_url, "YouTube", false, 0.0, &play_bin, &play_len);
    send_http_request(ctrl_fd, "POST", "/play", hdrs_bplist, play_bin, play_len);
    plist_mem_free(play_bin);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
    rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0);
    int req_id_404 = parse_fcup_request_id(fcup_req, rn);
    char *act_404 = NULL;
    int act_404_len = 0;
    build_fcup_response_bplist(req_id_404, master_url, master_body, mlen, 404, &act_404, &act_404_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs_bplist, act_404, act_404_len);
    plist_mem_free(act_404);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "400 Bad Request") != NULL);
    CHECK(st.video_play_calls == 1);

    /* 5. Status=0 with non-M3U8 garbage payload must still be rejected */
    build_play_bplist(item_bad0, master_url, "YouTube", false, 0.0, &play_bin, &play_len);
    send_http_request(ctrl_fd, "POST", "/play", hdrs_bplist, play_bin, play_len);
    plist_mem_free(play_bin);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "200 OK") != NULL);
    rn = read_http_message(ptth_fd, fcup_req, sizeof(fcup_req), 2000, NULL, NULL);
    CHECK(rn > 0);
    int req_id_bad0 = parse_fcup_request_id(fcup_req, rn);
    const char *bad_body = "not a playlist";
    char *act_bad0 = NULL;
    int act_bad0_len = 0;
    build_fcup_response_bplist(req_id_bad0, master_url, bad_body, (int) strlen(bad_body), 0, &act_bad0, &act_bad0_len);
    send_http_request(ctrl_fd, "POST", "/action", hdrs_bplist, act_bad0, act_bad0_len);
    plist_mem_free(act_bad0);
    n = read_http_message(ctrl_fd, resp, sizeof(resp), 2000, NULL, NULL);
    CHECK(n > 0 && strstr(resp, "400 Bad Request") != NULL);
    CHECK(st.video_play_calls == 1);

    close(ctrl_fd);
    close(ptth_fd);
    raop_stop_httpd(raop);
    CHECK(st.null_log_count == 0);
    CHECK(st.hls_missing_log_count == 0);
    destroy_test_raop(raop);
    printf("ios_mlhls_status0_and_staging_properties: PASS\n");
}

int main(void) {
    plist_track_reset();

    test_uri_and_bplist_and_fcup();
    test_standby_volume_mirror_lang_and_slots();
    test_loopback_lifecycle_and_takeover();
    test_ios_mlhls_status0_and_staging_properties();

    if (g_keyfile_path[0] != '\0') {
        unlink(g_keyfile_path);
    }

    plist_track_stats_t stats;
    plist_track_get_stats(&stats);
    CHECK(stats.wrong_frees == 0);
    CHECK(stats.double_frees == 0);
    CHECK(stats.open_roots == 0);
    CHECK(stats.open_strings == 0);
    CHECK(stats.open_serialized == 0);
    CHECK(stats.total_roots > 0);
    CHECK(stats.total_serialized > 0);

    printf("allocator_accounting: wrong_frees=%ld double_frees=%ld open_roots=%ld open_strings=%ld open_serialized=%ld\n",
           stats.wrong_frees, stats.double_frees, stats.open_roots, stats.open_strings, stats.open_serialized);
    printf("ALL_UXPLAY_PROTOCOL_CHECKS_PASSED\n");
    return 0;
}
