// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

/*
 * Native libmpv2 30 fps YouTube playback helper for Project Quack.
 *
 * Links against libmpv, libgbm, libEGL, libGLESv2, libdrm, and libpthread.
 * Auto-selects GPU DMA-BUF rendering (/dev/dri/renderD128 -> GBM XBGR8888 ->
 * EGLImage -> FBO -> MPV_RENDER_API_TYPE_OPENGL) with automatic software SHM
 * fallback (memfd_create RGBA -> MPV_RENDER_API_TYPE_SW), streaming frames
 * over `--video-sock` using the unixfd wire protocol and clock-paced
 * 44.1 kHz stereo S16LE PCM over `--audio-fd`.
 */

#define _GNU_SOURCE

#include <ctype.h>
#include <drm/drm_fourcc.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <errno.h>
#include <fcntl.h>
#include <gbm.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <math.h>
#include <mpv/client.h>
#include <mpv/render.h>
#include <mpv/render_gl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#ifndef EGL_PLATFORM_GBM_KHR
#define EGL_PLATFORM_GBM_KHR 0x31D7
#endif
#ifndef EGL_LINUX_DMA_BUF_EXT
#define EGL_LINUX_DMA_BUF_EXT 0x3270
#endif
#ifndef EGL_LINUX_DRM_FOURCC_EXT
#define EGL_LINUX_DRM_FOURCC_EXT 0x3271
#endif
#ifndef EGL_DMA_BUF_PLANE0_FD_EXT
#define EGL_DMA_BUF_PLANE0_FD_EXT 0x3272
#define EGL_DMA_BUF_PLANE0_OFFSET_EXT 0x3273
#define EGL_DMA_BUF_PLANE0_PITCH_EXT 0x3274
#endif
#ifndef EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#endif
#ifndef DRM_FORMAT_MOD_INVALID
#define DRM_FORMAT_MOD_INVALID 0x00ffffffffffffffULL
#endif
#ifndef GL_RGBA8
#define GL_RGBA8 0x8058
#endif
#ifndef F_SETPIPE_SZ
#define F_SETPIPE_SZ 1031
#endif

/* Wire protocol constants matching crates/quack/src/ui/mirror_video.rs */
#define CMD_NEW_BUFFER UINT32_C(0)
#define CMD_RELEASE_BUFFER UINT32_C(1)
#define CMD_CAPS UINT32_C(2)
#define CMD_EOS UINT32_C(3)
#define MEMORY_DMABUF UINT8_C(1)
#define GST_FORMAT_RGBA 11
#define GST_FORMAT_RGBX 15

#define NUM_SLOTS 3
#define MAX_WIDTH 1280
#define MAX_HEIGHT 720
#define AUDIO_BYTES_PER_SEC 176400ULL
#define AUDIO_SLICE_BYTES 4096
#define AUDIO_PIPE_BYTES 32768

typedef struct {
    bool active;
    struct gbm_bo *bo;
    int fd;
    uint32_t stride;
    uint32_t offset;
    uint64_t size;
    uint64_t modifier;
    EGLImageKHR egl_image;
    GLuint tex;
    GLuint fbo;
    uint8_t *sw_map;
} FrameSlot;

typedef struct {
    char *video_sock;
    int audio_fd;
    bool cli_audio_only;
    bool force_sw;

    mpv_handle *mpv;
    mpv_render_context *render_ctx;
    int wakeup_pipe[2];
    int sig_pipe[2];
    int apipe[2];

    /* Render backend state (owned by render_thread after startup check) */
    bool use_sw;
    int drm_fd;
    struct gbm_device *gbm_dev;
    EGLDisplay egl_dpy;
    EGLContext egl_ctx;
    PFNEGLCREATEIMAGEKHRPROC p_eglCreateImageKHR;
    PFNEGLDESTROYIMAGEKHRPROC p_eglDestroyImageKHR;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC p_glEGLImageTargetTexture2DOES;

    int listen_fd;
    int client_fd;
    bool client_caps_sent;
    uint8_t rx_buf[16];
    size_t rx_len;

    FrameSlot slots[NUM_SLOTS];
    int slot_w;
    int slot_h;
    bool in_use[NUM_SLOTS];
    uint64_t slot_frame_id[NUM_SLOTS];
    uint64_t slot_seq[NUM_SLOTS];
    uint64_t next_frame_id;
    uint64_t next_seq;
    pthread_mutex_t slot_lock;

    pthread_t r_thr;
    bool r_thr_started;
    pthread_t a_thr;
    bool a_thr_started;

    pthread_mutex_t render_lock;
    pthread_cond_t render_cond;
    bool render_dirty;
    bool render_stop;

    pthread_mutex_t audio_lock;
    bool playing;
    bool paused;
    bool discard_audio;
    bool quitting;

    pthread_mutex_t stdout_lock;
    pthread_mutex_t stats_lock;
    uint64_t frame_count;
    uint64_t last_stats_frames;
    int64_t last_stats_ms;
    int64_t last_pos_ms;
    int64_t load_started_ms;
    bool first_frame_sent;
    bool caps_event_sent;
    int caps_sent_w;
    int caps_sent_h;
    int caps_sent_fps_num;
    int video_w;
    int video_h;
    int obs_vw;
    int obs_vh;
    double obs_fps;
    double obs_pos;
    double obs_dur;
    bool obs_has_pos;

    bool current_audio_only;
    bool stop_requested;
    uint64_t seek_req_id;
    uint64_t pending_seek_req;
    char *pending_audio_url;
} PlayerApp;

static int g_sig_pipe_wr = -1;

static void on_term_signal(int sig) {
    (void)sig;
    if (g_sig_pipe_wr >= 0) {
        uint8_t b = 1;
        ssize_t r = write(g_sig_pipe_wr, &b, 1);
        (void)r;
    }
}

static int64_t monotonic_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000LL + (int64_t)(ts.tv_nsec / 1000000LL);
}

static void emit_json_escaped(const char *s) {
    putchar('"');
    if (s) {
        for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
            unsigned char c = *p;
            switch (c) {
            case '"': fputs("\\\"", stdout); break;
            case '\\': fputs("\\\\", stdout); break;
            case '\b': fputs("\\b", stdout); break;
            case '\f': fputs("\\f", stdout); break;
            case '\n': fputs("\\n", stdout); break;
            case '\r': fputs("\\r", stdout); break;
            case '\t': fputs("\\t", stdout); break;
            default:
                if (c < 0x20) {
                    printf("\\u%04x", (unsigned int)c);
                } else {
                    putchar((int)c);
                }
                break;
            }
        }
    }
    putchar('"');
}

static void emit_state(PlayerApp *app, const char *state) {
    pthread_mutex_lock(&app->stdout_lock);
    fputs("@yt {\"event\":\"state\",\"state\":", stdout);
    emit_json_escaped(state);
    fputs("}\n", stdout);
    fflush(stdout);
    pthread_mutex_unlock(&app->stdout_lock);
}

static void emit_error(PlayerApp *app, const char *msg) {
    pthread_mutex_lock(&app->stdout_lock);
    fputs("@yt {\"event\":\"error\",\"message\":", stdout);
    emit_json_escaped(msg ? msg : "unknown error");
    fputs("}\n", stdout);
    fflush(stdout);
    pthread_mutex_unlock(&app->stdout_lock);
}

/* ---- Minimal single-line JSON helpers ---- */

static const char *find_json_value(const char *json, const char *key) {
    if (!json || !key) {
        return NULL;
    }
    size_t key_len = strlen(key);
    const char *p = json;
    while (*p) {
        if (*p == '"') {
            const char *start = p + 1;
            const char *q = start;
            bool escaped = false;
            while (*q && (escaped || *q != '"')) {
                if (escaped) {
                    escaped = false;
                } else if (*q == '\\') {
                    escaped = true;
                }
                ++q;
            }
            if (!*q) {
                return NULL;
            }
            size_t tok_len = (size_t)(q - start);
            const char *after = q + 1;
            while (*after && isspace((unsigned char)*after)) {
                ++after;
            }
            if (*after == ':' && tok_len == key_len && strncmp(start, key, key_len) == 0) {
                ++after;
                while (*after && isspace((unsigned char)*after)) {
                    ++after;
                }
                return after;
            }
            p = q + 1;
        } else {
            ++p;
        }
    }
    return NULL;
}

static char *json_extract_string(const char *json, const char *key) {
    const char *after = find_json_value(json, key);
    if (!after || strncmp(after, "null", 4) == 0 || *after != '"') {
        return NULL;
    }
    ++after;
    size_t cap = 128;
    size_t len = 0;
    char *out = malloc(cap);
    if (!out) {
        return NULL;
    }
    while (*after && *after != '"') {
        char ch = *after;
        if (ch == '\\' && after[1]) {
            ++after;
            switch (*after) {
            case '"': ch = '"'; break;
            case '\\': ch = '\\'; break;
            case '/': ch = '/'; break;
            case 'b': ch = '\b'; break;
            case 'f': ch = '\f'; break;
            case 'n': ch = '\n'; break;
            case 'r': ch = '\r'; break;
            case 't': ch = '\t'; break;
            default: ch = *after; break;
            }
        }
        if (len + 2 >= cap) {
            cap *= 2;
            char *next = realloc(out, cap);
            if (!next) {
                free(out);
                return NULL;
            }
            out = next;
        }
        out[len++] = ch;
        ++after;
    }
    out[len] = '\0';
    return out;
}

static bool json_extract_bool(const char *json, const char *key, bool def_val) {
    const char *p = find_json_value(json, key);
    if (!p) {
        return def_val;
    }
    if (strncmp(p, "true", 4) == 0) {
        return true;
    }
    if (strncmp(p, "false", 5) == 0) {
        return false;
    }
    return def_val;
}

static int64_t json_extract_i64(const char *json, const char *key, int64_t def_val) {
    const char *p = find_json_value(json, key);
    if (!p || (*p != '-' && !isdigit((unsigned char)*p))) {
        return def_val;
    }
    char *end = NULL;
    long long v = strtoll(p, &end, 10);
    if (end == p) {
        return def_val;
    }
    return (int64_t)v;
}

/* ---- Little-endian serialization ---- */

static void put_u16_le(uint8_t *dst, uint16_t v) {
    dst[0] = (uint8_t)(v & 0xffu);
    dst[1] = (uint8_t)((v >> 8) & 0xffu);
}

static void put_u32_le(uint8_t *dst, uint32_t v) {
    dst[0] = (uint8_t)(v & 0xffu);
    dst[1] = (uint8_t)((v >> 8) & 0xffu);
    dst[2] = (uint8_t)((v >> 16) & 0xffu);
    dst[3] = (uint8_t)((v >> 24) & 0xffu);
}

static void put_i32_le(uint8_t *dst, int32_t v) {
    put_u32_le(dst, (uint32_t)v);
}

static void put_u64_le(uint8_t *dst, uint64_t v) {
    for (int i = 0; i < 8; ++i) {
        dst[i] = (uint8_t)((v >> (8 * i)) & 0xffu);
    }
}

static uint32_t get_u32_le(const uint8_t *src) {
    return (uint32_t)src[0]
        | ((uint32_t)src[1] << 8)
        | ((uint32_t)src[2] << 16)
        | ((uint32_t)src[3] << 24);
}

static uint64_t get_u64_le(const uint8_t *src) {
    uint64_t v = 0;
    for (int i = 0; i < 8; ++i) {
        v |= ((uint64_t)src[i]) << (8 * i);
    }
    return v;
}

/* ---- Video socket transport & slot management ---- */

static int open_video_listen_socket(const char *path) {
    if (!path || !*path) {
        return -1;
    }
    (void)unlink(path);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        return -1;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(addr.sun_path)) {
        close(fd);
        return -1;
    }
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", path);
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    if (listen(fd, 4) != 0) {
        close(fd);
        (void)unlink(path);
        return -1;
    }
    return fd;
}

static void close_video_client(PlayerApp *app) {
    if (app->client_fd >= 0) {
        close(app->client_fd);
        app->client_fd = -1;
    }
    app->client_caps_sent = false;
    app->rx_len = 0;
    pthread_mutex_lock(&app->slot_lock);
    for (int i = 0; i < NUM_SLOTS; ++i) {
        app->in_use[i] = false;
    }
    pthread_mutex_unlock(&app->slot_lock);
}

static void accept_or_drain_video_client(PlayerApp *app) {
    if (app->listen_fd >= 0 && app->client_fd < 0) {
        int cfd = accept4(app->listen_fd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
        if (cfd >= 0) {
            app->client_fd = cfd;
            app->client_caps_sent = false;
            app->rx_len = 0;
            pthread_mutex_lock(&app->slot_lock);
            for (int i = 0; i < NUM_SLOTS; ++i) {
                app->in_use[i] = false;
            }
            pthread_mutex_unlock(&app->slot_lock);
        }
    }

    if (app->client_fd < 0) {
        return;
    }

    for (;;) {
        ssize_t n = recv(app->client_fd, app->rx_buf + app->rx_len,
            sizeof(app->rx_buf) - app->rx_len, MSG_DONTWAIT);
        if (n > 0) {
            app->rx_len += (size_t)n;
            if (app->rx_len == sizeof(app->rx_buf)) {
                uint32_t kind = get_u32_le(app->rx_buf);
                uint32_t size = get_u32_le(app->rx_buf + 4);
                uint64_t rel_id = get_u64_le(app->rx_buf + 8);
                app->rx_len = 0;
                if (kind == CMD_RELEASE_BUFFER && size == 8) {
                    pthread_mutex_lock(&app->slot_lock);
                    for (int i = 0; i < NUM_SLOTS; ++i) {
                        if (app->in_use[i] && app->slot_frame_id[i] == rel_id) {
                            app->in_use[i] = false;
                            break;
                        }
                    }
                    pthread_mutex_unlock(&app->slot_lock);
                }
            }
        } else if (n == 0) {
            close_video_client(app);
            return;
        } else {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                break;
            }
            close_video_client(app);
            return;
        }
    }
}

static bool send_socket_msg(PlayerApp *app, uint32_t kind, const uint8_t *payload,
    size_t payload_len, int attach_fd) {
    if (app->client_fd < 0) {
        return false;
    }
    uint8_t head[8];
    put_u32_le(head, kind);
    put_u32_le(head + 4, (uint32_t)payload_len);

    struct iovec iov[2];
    int iovcnt = 1;
    iov[0].iov_base = head;
    iov[0].iov_len = sizeof(head);
    if (payload && payload_len > 0) {
        iov[1].iov_base = (void *)payload;
        iov[1].iov_len = payload_len;
        iovcnt = 2;
    }

    union {
        struct cmsghdr align;
        uint8_t buf[CMSG_SPACE(sizeof(int))];
    } cmsg_u;
    bool sent_first = false;
    size_t offset = 0;
    size_t total = sizeof(head) + payload_len;

    while (offset < total) {
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));

        struct iovec cur_iov[2];
        int cur_cnt = 0;
        if (offset < sizeof(head)) {
            cur_iov[cur_cnt].iov_base = head + offset;
            cur_iov[cur_cnt].iov_len = sizeof(head) - offset;
            cur_cnt++;
            if (iovcnt == 2) {
                cur_iov[cur_cnt].iov_base = iov[1].iov_base;
                cur_iov[cur_cnt].iov_len = iov[1].iov_len;
                cur_cnt++;
            }
        } else {
            size_t p_off = offset - sizeof(head);
            cur_iov[cur_cnt].iov_base = (uint8_t *)payload + p_off;
            cur_iov[cur_cnt].iov_len = payload_len - p_off;
            cur_cnt++;
        }

        msg.msg_iov = cur_iov;
        msg.msg_iovlen = (size_t)cur_cnt;
        if (!sent_first && attach_fd >= 0) {
            memset(&cmsg_u, 0, sizeof(cmsg_u));
            msg.msg_control = cmsg_u.buf;
            msg.msg_controllen = sizeof(cmsg_u.buf);
            struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
            cmsg->cmsg_level = SOL_SOCKET;
            cmsg->cmsg_type = SCM_RIGHTS;
            cmsg->cmsg_len = CMSG_LEN(sizeof(int));
            memcpy(CMSG_DATA(cmsg), &attach_fd, sizeof(int));
        }

        ssize_t n = sendmsg(app->client_fd, &msg, MSG_NOSIGNAL);
        if (n > 0) {
            sent_first = true;
            offset += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd pfd = { .fd = app->client_fd, .events = POLLOUT, .revents = 0 };
            int pr = poll(&pfd, 1, 50);
            if (pr <= 0) {
                close_video_client(app);
                return false;
            }
        } else {
            close_video_client(app);
            return false;
        }
    }
    return true;
}

static bool send_caps_msg(PlayerApp *app, int w, int h) {
    char caps[256];
    int len = snprintf(caps, sizeof(caps),
        app->use_sw
            ? "video/x-raw, format=(string)RGBA, width=(int)%d, height=(int)%d, interlace-mode=(string)progressive"
            : "video/x-raw(memory:DMABuf), format=(string)RGBx, width=(int)%d, height=(int)%d, interlace-mode=(string)progressive",
        w, h);
    if (len <= 0 || (size_t)len >= sizeof(caps)) {
        return false;
    }
    return send_socket_msg(app, CMD_CAPS, (const uint8_t *)caps, (size_t)len + 1, -1);
}

static bool send_frame_msg(PlayerApp *app, int slot, uint64_t frame_id) {
    const FrameSlot *s = &app->slots[slot];
    /* 56-byte NEW_BUFFER header + 16-byte memory + 54-byte GstVideoMeta = 126 bytes */
    uint8_t buf[126];
    memset(buf, 0, sizeof(buf));

    put_u64_le(buf + 0, frame_id);
    buf[52] = app->use_sw ? 0u : MEMORY_DMABUF;
    buf[53] = 1u; /* n_memory */
    put_u16_le(buf + 54, 1u); /* n_meta */

    /* Memory entry (size, offset) */
    put_u64_le(buf + 56, s->size);
    put_u64_le(buf + 64, app->use_sw ? 0ULL : (uint64_t)s->offset);

    /* GstVideoMeta entry: [total:u32][name_len:u32]["GstVideoMeta"][0][0][32-byte body] */
    static const char meta_name[] = "GstVideoMeta";
    const uint32_t name_len = 12;
    const uint32_t body_len = 32;
    const uint32_t total = 8u + name_len + 2u + body_len;
    uint8_t *m = buf + 72;
    put_u32_le(m + 0, total);
    put_u32_le(m + 4, name_len);
    memcpy(m + 8, meta_name, name_len);
    m[20] = 0;
    m[21] = 0;
    uint8_t *body = m + 22;
    put_i32_le(body + 0, 0); /* flags */
    put_i32_le(body + 4, app->use_sw ? GST_FORMAT_RGBA : GST_FORMAT_RGBX);
    put_i32_le(body + 8, app->slot_w);
    put_i32_le(body + 12, app->slot_h);
    put_i32_le(body + 16, 1); /* n_planes */
    put_u64_le(body + 20, 0ULL); /* plane 0 offset relative to memory */
    put_i32_le(body + 28, (int32_t)s->stride);

    return send_socket_msg(app, CMD_NEW_BUFFER, buf, sizeof(buf), s->fd);
}

/* ---- GBM / EGL / SW frame buffer allocation ---- */

static void destroy_frame_slots(PlayerApp *app) {
    pthread_mutex_lock(&app->slot_lock);
    for (int i = 0; i < NUM_SLOTS; ++i) {
        FrameSlot *s = &app->slots[i];
        if (!s->active) {
            continue;
        }
        if (s->sw_map) {
            munmap(s->sw_map, (size_t)s->size);
            s->sw_map = NULL;
        }
        if (s->fbo) {
            glDeleteFramebuffers(1, &s->fbo);
            s->fbo = 0;
        }
        if (s->tex) {
            glDeleteTextures(1, &s->tex);
            s->tex = 0;
        }
        if (s->egl_image != EGL_NO_IMAGE_KHR && app->p_eglDestroyImageKHR && app->egl_dpy != EGL_NO_DISPLAY) {
            app->p_eglDestroyImageKHR(app->egl_dpy, s->egl_image);
            s->egl_image = EGL_NO_IMAGE_KHR;
        }
        if (s->fd >= 0) {
            close(s->fd);
            s->fd = -1;
        }
        if (s->bo) {
            gbm_bo_destroy(s->bo);
            s->bo = NULL;
        }
        s->active = false;
        app->in_use[i] = false;
    }
    app->slot_w = 0;
    app->slot_h = 0;
    pthread_mutex_unlock(&app->slot_lock);
}

static bool init_gpu_slots(PlayerApp *app, int w, int h) {
    for (int i = 0; i < NUM_SLOTS; ++i) {
        FrameSlot *s = &app->slots[i];
        memset(s, 0, sizeof(*s));
        s->fd = -1;
        s->egl_image = EGL_NO_IMAGE_KHR;

        s->bo = gbm_bo_create(app->gbm_dev, (uint32_t)w, (uint32_t)h,
            GBM_FORMAT_XBGR8888, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
        if (!s->bo) {
            s->bo = gbm_bo_create(app->gbm_dev, (uint32_t)w, (uint32_t)h,
                GBM_FORMAT_XBGR8888, GBM_BO_USE_RENDERING);
        }
        if (!s->bo) {
            destroy_frame_slots(app);
            return false;
        }
        s->fd = gbm_bo_get_fd(s->bo);
        if (s->fd < 0) {
            destroy_frame_slots(app);
            return false;
        }
        s->stride = gbm_bo_get_stride(s->bo);
        s->offset = gbm_bo_get_offset(s->bo, 0);
        s->modifier = gbm_bo_get_modifier(s->bo);
        s->size = (uint64_t)s->stride * (uint64_t)h;

        EGLint attrs_no_mod[] = {
            EGL_WIDTH, (EGLint)w,
            EGL_HEIGHT, (EGLint)h,
            EGL_LINUX_DRM_FOURCC_EXT, (EGLint)GBM_FORMAT_XBGR8888,
            EGL_DMA_BUF_PLANE0_FD_EXT, s->fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT, (EGLint)s->offset,
            EGL_DMA_BUF_PLANE0_PITCH_EXT, (EGLint)s->stride,
            EGL_NONE
        };
        EGLint attrs_mod[] = {
            EGL_WIDTH, (EGLint)w,
            EGL_HEIGHT, (EGLint)h,
            EGL_LINUX_DRM_FOURCC_EXT, (EGLint)GBM_FORMAT_XBGR8888,
            EGL_DMA_BUF_PLANE0_FD_EXT, s->fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT, (EGLint)s->offset,
            EGL_DMA_BUF_PLANE0_PITCH_EXT, (EGLint)s->stride,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (EGLint)(s->modifier & 0xffffffffULL),
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (EGLint)(s->modifier >> 32),
            EGL_NONE
        };

        s->egl_image = EGL_NO_IMAGE_KHR;
        if (s->modifier != DRM_FORMAT_MOD_INVALID && s->modifier != 0ULL) {
            s->egl_image = app->p_eglCreateImageKHR(app->egl_dpy, EGL_NO_CONTEXT,
                EGL_LINUX_DMA_BUF_EXT, NULL, attrs_mod);
        }
        if (s->egl_image == EGL_NO_IMAGE_KHR) {
            s->egl_image = app->p_eglCreateImageKHR(app->egl_dpy, EGL_NO_CONTEXT,
                EGL_LINUX_DMA_BUF_EXT, NULL, attrs_no_mod);
        }
        if (s->egl_image == EGL_NO_IMAGE_KHR) {
            destroy_frame_slots(app);
            return false;
        }

        glGenTextures(1, &s->tex);
        glBindTexture(GL_TEXTURE_2D, s->tex);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        app->p_glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, s->egl_image);
        glBindTexture(GL_TEXTURE_2D, 0);

        glGenFramebuffers(1, &s->fbo);
        glBindFramebuffer(GL_FRAMEBUFFER, s->fbo);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, s->tex, 0);
        GLenum fb_status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        if (fb_status != GL_FRAMEBUFFER_COMPLETE) {
            s->active = true;
            destroy_frame_slots(app);
            return false;
        }
        s->active = true;
    }
    app->slot_w = w;
    app->slot_h = h;
    return true;
}

static bool init_sw_slots(PlayerApp *app, int w, int h) {
    uint64_t stride = (uint64_t)w * 4ULL;
    uint64_t size = stride * (uint64_t)h;
    for (int i = 0; i < NUM_SLOTS; ++i) {
        FrameSlot *s = &app->slots[i];
        memset(s, 0, sizeof(*s));
        s->egl_image = EGL_NO_IMAGE_KHR;
        s->fd = memfd_create("quack-yt-sw", MFD_CLOEXEC);
        if (s->fd < 0) {
            destroy_frame_slots(app);
            return false;
        }
        if (ftruncate(s->fd, (off_t)size) != 0) {
            close(s->fd);
            s->fd = -1;
            destroy_frame_slots(app);
            return false;
        }
        void *p = mmap(NULL, (size_t)size, PROT_READ | PROT_WRITE, MAP_SHARED, s->fd, 0);
        if (p == MAP_FAILED) {
            close(s->fd);
            s->fd = -1;
            destroy_frame_slots(app);
            return false;
        }
        s->sw_map = (uint8_t *)p;
        s->stride = (uint32_t)stride;
        s->offset = 0;
        s->size = size;
        s->active = true;
    }
    app->slot_w = w;
    app->slot_h = h;
    return true;
}

static bool init_gpu_display(PlayerApp *app) {
    app->drm_fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (app->drm_fd < 0) {
        return false;
    }
    app->gbm_dev = gbm_create_device(app->drm_fd);
    if (!app->gbm_dev) {
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }

    PFNEGLGETPLATFORMDISPLAYEXTPROC get_plat =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (get_plat) {
        app->egl_dpy = get_plat(EGL_PLATFORM_GBM_KHR, app->gbm_dev, NULL);
    } else {
        app->egl_dpy = eglGetDisplay((EGLNativeDisplayType)app->gbm_dev);
    }
    if (app->egl_dpy == EGL_NO_DISPLAY) {
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }
    if (!eglInitialize(app->egl_dpy, NULL, NULL) || !eglBindAPI(EGL_OPENGL_ES_API)) {
        eglTerminate(app->egl_dpy);
        app->egl_dpy = EGL_NO_DISPLAY;
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }

    static const EGLint cfg_attrs[] = {
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8,
        EGL_GREEN_SIZE, 8,
        EGL_BLUE_SIZE, 8,
        EGL_NONE
    };
    EGLConfig cfg = NULL;
    EGLint num_cfg = 0;
    (void)eglChooseConfig(app->egl_dpy, cfg_attrs, &cfg, 1, &num_cfg);

    static const EGLint ctx_attrs[] = {
        EGL_CONTEXT_CLIENT_VERSION, 2,
        EGL_NONE
    };
    app->egl_ctx = eglCreateContext(app->egl_dpy, num_cfg > 0 ? cfg : NULL, EGL_NO_CONTEXT, ctx_attrs);
    if (app->egl_ctx == EGL_NO_CONTEXT && num_cfg > 0) {
        app->egl_ctx = eglCreateContext(app->egl_dpy, NULL, EGL_NO_CONTEXT, ctx_attrs);
    }
    if (app->egl_ctx == EGL_NO_CONTEXT) {
        eglTerminate(app->egl_dpy);
        app->egl_dpy = EGL_NO_DISPLAY;
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }

    app->p_eglCreateImageKHR = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
    app->p_eglDestroyImageKHR = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
    app->p_glEGLImageTargetTexture2DOES =
        (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");
    if (!app->p_eglCreateImageKHR || !app->p_eglDestroyImageKHR || !app->p_glEGLImageTargetTexture2DOES) {
        eglDestroyContext(app->egl_dpy, app->egl_ctx);
        app->egl_ctx = EGL_NO_CONTEXT;
        eglTerminate(app->egl_dpy);
        app->egl_dpy = EGL_NO_DISPLAY;
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }

    if (!eglMakeCurrent(app->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, app->egl_ctx)) {
        eglDestroyContext(app->egl_dpy, app->egl_ctx);
        app->egl_ctx = EGL_NO_CONTEXT;
        eglTerminate(app->egl_dpy);
        app->egl_dpy = EGL_NO_DISPLAY;
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
        close(app->drm_fd);
        app->drm_fd = -1;
        return false;
    }
    eglMakeCurrent(app->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    return true;
}

static void shutdown_gpu_display(PlayerApp *app) {
    if (app->egl_dpy != EGL_NO_DISPLAY) {
        eglMakeCurrent(app->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (app->egl_ctx != EGL_NO_CONTEXT) {
            eglDestroyContext(app->egl_dpy, app->egl_ctx);
            app->egl_ctx = EGL_NO_CONTEXT;
        }
        eglTerminate(app->egl_dpy);
        app->egl_dpy = EGL_NO_DISPLAY;
    }
    if (app->gbm_dev) {
        gbm_device_destroy(app->gbm_dev);
        app->gbm_dev = NULL;
    }
    if (app->drm_fd >= 0) {
        close(app->drm_fd);
        app->drm_fd = -1;
    }
}

static void *mpv_get_proc_addr(void *ctx, const char *name) {
    (void)ctx;
    return (void *)eglGetProcAddress(name);
}

static void on_mpv_render_update(void *ctx) {
    PlayerApp *app = (PlayerApp *)ctx;
    pthread_mutex_lock(&app->render_lock);
    app->render_dirty = true;
    pthread_cond_signal(&app->render_cond);
    pthread_mutex_unlock(&app->render_lock);
}

static void on_mpv_wakeup(void *ctx) {
    PlayerApp *app = (PlayerApp *)ctx;
    uint8_t b = 1;
    ssize_t r = write(app->wakeup_pipe[1], &b, 1);
    (void)r;
}

static void compute_target_dims(int vw, int vh, int *out_w, int *out_h) {
    if (vw <= 0 || vh <= 0) {
        *out_w = MAX_WIDTH;
        *out_h = MAX_HEIGHT;
        return;
    }
    if (vw <= MAX_WIDTH && vh <= MAX_HEIGHT) {
        *out_w = vw;
        *out_h = vh;
        return;
    }
    double sx = (double)MAX_WIDTH / (double)vw;
    double sy = (double)MAX_HEIGHT / (double)vh;
    double scale = sx < sy ? sx : sy;
    int w = (int)floor((double)vw * scale + 0.5);
    int h = (int)floor((double)vh * scale + 0.5);
    if (w > MAX_WIDTH) w = MAX_WIDTH;
    if (h > MAX_HEIGHT) h = MAX_HEIGHT;
    if (w < 2) w = 2;
    if (h < 2) h = 2;
    *out_w = w;
    *out_h = h;
}

static int acquire_oldest_free_slot(PlayerApp *app) {
    pthread_mutex_lock(&app->slot_lock);
    int best = -1;
    uint64_t best_seq = UINT64_MAX;
    for (int i = 0; i < NUM_SLOTS; ++i) {
        if (app->slots[i].active && !app->in_use[i] && app->slot_seq[i] <= best_seq) {
            best = i;
            best_seq = app->slot_seq[i];
        }
    }
    pthread_mutex_unlock(&app->slot_lock);
    return best;
}

static void *render_thread_main(void *arg) {
    PlayerApp *app = (PlayerApp *)arg;

    if (!app->use_sw) {
        if (!eglMakeCurrent(app->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, app->egl_ctx)) {
            app->use_sw = true;
            shutdown_gpu_display(app);
        } else {
            mpv_opengl_init_params gl_init = {
                .get_proc_address = mpv_get_proc_addr,
                .get_proc_address_ctx = NULL,
            };
            mpv_render_param params[] = {
                { MPV_RENDER_PARAM_API_TYPE, MPV_RENDER_API_TYPE_OPENGL },
                { MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, &gl_init },
                { MPV_RENDER_PARAM_INVALID, NULL }
            };
            if (mpv_render_context_create(&app->render_ctx, app->mpv, params) < 0) {
                app->use_sw = true;
                shutdown_gpu_display(app);
            }
        }
    }

    if (app->use_sw) {
        mpv_render_param params[] = {
            { MPV_RENDER_PARAM_API_TYPE, MPV_RENDER_API_TYPE_SW },
            { MPV_RENDER_PARAM_INVALID, NULL }
        };
        if (mpv_render_context_create(&app->render_ctx, app->mpv, params) < 0) {
            emit_error(app, "failed to create libmpv render context");
            return NULL;
        }
    }

    mpv_render_context_set_update_callback(app->render_ctx, on_mpv_render_update, app);

    bool frame_retry_needed = false;
    for (;;) {
        pthread_mutex_lock(&app->render_lock);
        while (!app->render_dirty && !app->render_stop) {
            struct timespec ts;
            clock_gettime(CLOCK_REALTIME, &ts);
            ts.tv_nsec += 50 * 1000000L;
            if (ts.tv_nsec >= 1000000000L) {
                ts.tv_sec += 1;
                ts.tv_nsec -= 1000000000L;
            }
            int rc = pthread_cond_timedwait(&app->render_cond, &app->render_lock, &ts);
            if (rc == ETIMEDOUT) break;
        }
        bool stopping = app->render_stop;
        app->render_dirty = false;
        pthread_mutex_unlock(&app->render_lock);

        if (stopping) {
            break;
        }

        bool had_client = app->client_fd >= 0;
        accept_or_drain_video_client(app);
        /* Returning to a paused video opens a new socket without an mpv callback. */
        bool new_client = !had_client && app->client_fd >= 0;
        uint64_t flags = mpv_render_context_update(app->render_ctx);
        if (!new_client && !frame_retry_needed && !(flags & MPV_RENDER_UPDATE_FRAME)) {
            continue;
        }

        int vw = 0, vh = 0;
        pthread_mutex_lock(&app->stats_lock);
        vw = app->obs_vw;
        vh = app->obs_vh;
        pthread_mutex_unlock(&app->stats_lock);
        int target_w = 0, target_h = 0;
        compute_target_dims(vw, vh, &target_w, &target_h);

        if (app->slot_w != target_w || app->slot_h != target_h) {
            destroy_frame_slots(app);
            bool ok = app->use_sw
                ? init_sw_slots(app, target_w, target_h)
                : init_gpu_slots(app, target_w, target_h);
            if (!ok && !app->use_sw) {
                /* Automatic SW fallback if GPU BO/EGLImage allocation fails */
                mpv_render_context_set_update_callback(app->render_ctx, NULL, NULL);
                mpv_render_context_free(app->render_ctx);
                app->render_ctx = NULL;
                shutdown_gpu_display(app);
                app->use_sw = true;
                mpv_render_param sw_params[] = {
                    { MPV_RENDER_PARAM_API_TYPE, MPV_RENDER_API_TYPE_SW },
                    { MPV_RENDER_PARAM_INVALID, NULL }
                };
                if (mpv_render_context_create(&app->render_ctx, app->mpv, sw_params) < 0) {
                    emit_error(app, "libmpv SW fallback render context failed");
                    break;
                }
                mpv_render_context_set_update_callback(app->render_ctx, on_mpv_render_update, app);
                ok = init_sw_slots(app, target_w, target_h);
            }
            if (!ok) {
                continue;
            }
            app->client_caps_sent = false;
        }

        accept_or_drain_video_client(app);
        int slot = acquire_oldest_free_slot(app);
        if (slot < 0) {
            /* No more update callbacks are guaranteed after a paused seek. */
            frame_retry_needed = true;
            continue;
        }

        frame_retry_needed = false;
        int render_rc = -1;
        if (!app->use_sw) {
            mpv_opengl_fbo fbo = {
                .fbo = (int)app->slots[slot].fbo,
                .w = target_w,
                .h = target_h,
                .internal_format = 0
            };
            int flip_y = 0;
            mpv_render_param rparams[] = {
                { MPV_RENDER_PARAM_OPENGL_FBO, &fbo },
                { MPV_RENDER_PARAM_FLIP_Y, &flip_y },
                { MPV_RENDER_PARAM_INVALID, NULL }
            };
            render_rc = mpv_render_context_render(app->render_ctx, rparams);
            glFinish();
        } else {
            int sw_size[2] = { target_w, target_h };
            size_t sw_stride = (size_t)app->slots[slot].stride;
            mpv_render_param rparams[] = {
                { MPV_RENDER_PARAM_SW_SIZE, sw_size },
                { MPV_RENDER_PARAM_SW_FORMAT, "rgba" },
                { MPV_RENDER_PARAM_SW_STRIDE, &sw_stride },
                { MPV_RENDER_PARAM_SW_POINTER, app->slots[slot].sw_map },
                { MPV_RENDER_PARAM_INVALID, NULL }
            };
            render_rc = mpv_render_context_render(app->render_ctx, rparams);
        }

        if (render_rc < 0) {
            continue;
        }
        mpv_render_context_report_swap(app->render_ctx);

        bool has_obs_dims = (vw > 0 && vh > 0);
        bool emit_caps = false;
        bool emit_first = false;
        int64_t latency_ms = 0;
        int fps_num = 30000;
        pthread_mutex_lock(&app->stats_lock);
        app->frame_count += 1;
        app->video_w = target_w;
        app->video_h = target_h;
        double fps = app->obs_fps;
        fps_num = (fps > 0.5 && fps < 240.0) ? (int)floor(fps * 1000.0 + 0.5) : 30000;
        if (!app->caps_event_sent && (has_obs_dims || !app->first_frame_sent)) {
            if (target_w != app->caps_sent_w
                || target_h != app->caps_sent_h
                || fps_num != app->caps_sent_fps_num) {
                emit_caps = true;
                app->caps_sent_w = target_w;
                app->caps_sent_h = target_h;
                app->caps_sent_fps_num = fps_num;
            }
            if (has_obs_dims) {
                app->caps_event_sent = true;
            }
        }
        if (!app->first_frame_sent) {
            app->first_frame_sent = true;
            emit_first = true;
            int64_t now = monotonic_ms();
            app->last_stats_ms = now;
            app->last_stats_frames = 0;
            if (app->load_started_ms > 0) {
                latency_ms = now - app->load_started_ms;
            }
        }
        pthread_mutex_unlock(&app->stats_lock);

        if (emit_caps) {
            pthread_mutex_lock(&app->stdout_lock);
            printf("@yt {\"event\":\"caps\",\"width\":%d,\"height\":%d,\"fps_num\":%d,\"fps_den\":1000}\n",
                target_w, target_h, fps_num);
            fflush(stdout);
            pthread_mutex_unlock(&app->stdout_lock);
        }
        if (emit_first) {
            pthread_mutex_lock(&app->stdout_lock);
            printf("@yt {\"event\":\"first_frame\",\"width\":%d,\"height\":%d,\"latency_ms\":%lld}\n",
                target_w, target_h, (long long)latency_ms);
            fflush(stdout);
            pthread_mutex_unlock(&app->stdout_lock);
        }

        if (app->client_fd >= 0) {
            if (!app->client_caps_sent) {
                if (send_caps_msg(app, target_w, target_h)) {
                    app->client_caps_sent = true;
                }
            }
            if (app->client_fd >= 0) {
                uint64_t fid = ++app->next_frame_id;
                uint64_t seq = ++app->next_seq;
                pthread_mutex_lock(&app->slot_lock);
                app->in_use[slot] = true;
                app->slot_frame_id[slot] = fid;
                app->slot_seq[slot] = seq;
                pthread_mutex_unlock(&app->slot_lock);

                if (!send_frame_msg(app, slot, fid)) {
                    pthread_mutex_lock(&app->slot_lock);
                    app->in_use[slot] = false;
                    pthread_mutex_unlock(&app->slot_lock);
                }
            }
        }
    }

    if (app->render_ctx) {
        mpv_render_context_set_update_callback(app->render_ctx, NULL, NULL);
        mpv_render_context_free(app->render_ctx);
        app->render_ctx = NULL;
    }
    destroy_frame_slots(app);
    if (!app->use_sw) {
        shutdown_gpu_display(app);
    }
    return NULL;
}

/* ---- Clock-paced PCM audio thread ---- */

static bool write_all_audio(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            return false;
        }
    }
    return true;
}

static void *audio_pacer_thread(void *arg) {
    PlayerApp *app = (PlayerApp *)arg;
    uint8_t buf[AUDIO_SLICE_BYTES];
    bool paced_active = false;
    struct timespec base_ts = { 0, 0 };
    uint64_t total_bytes = 0;

    for (;;) {
        ssize_t n = read(app->apipe[0], buf, sizeof(buf));
        if (n == 0) {
            break;
        }
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }

        pthread_mutex_lock(&app->audio_lock);
        bool active = app->playing && !app->paused && !app->discard_audio && !app->quitting;
        pthread_mutex_unlock(&app->audio_lock);

        if (!active) {
            /* Drain and discard immediately without sleeping or writing to --audio-fd */
            paced_active = false;
            total_bytes = 0;
            continue;
        }

        if (!paced_active) {
            clock_gettime(CLOCK_MONOTONIC, &base_ts);
            total_bytes = 0;
            paced_active = true;
        }

        if (app->audio_fd >= 0) {
            (void)write_all_audio(app->audio_fd, buf, (size_t)n);
        }

        total_bytes += (uint64_t)n;
        uint64_t delta_ns = (total_bytes * 1000000000ULL) / AUDIO_BYTES_PER_SEC;
        struct timespec target = base_ts;
        target.tv_sec += (time_t)(delta_ns / 1000000000ULL);
        target.tv_nsec += (long)(delta_ns % 1000000000ULL);
        if (target.tv_nsec >= 1000000000L) {
            target.tv_sec += 1;
            target.tv_nsec -= 1000000000L;
        }

        for (;;) {
            pthread_mutex_lock(&app->audio_lock);
            bool abort_sleep = app->quitting || app->paused || app->discard_audio || !app->playing;
            pthread_mutex_unlock(&app->audio_lock);
            if (abort_sleep) {
                paced_active = false;
                break;
            }
            int rc = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &target, NULL);
            if (rc == 0 || rc != EINTR) {
                break;
            }
        }
    }
    return NULL;
}

/* ---- Command & mpv event handling ---- */

static void set_audio_flags(PlayerApp *app, int playing, int paused, int discard) {
    pthread_mutex_lock(&app->audio_lock);
    if (playing >= 0) app->playing = playing != 0;
    if (paused >= 0) app->paused = paused != 0;
    if (discard >= 0) app->discard_audio = discard != 0;
    pthread_mutex_unlock(&app->audio_lock);
}

static void handle_load_command(PlayerApp *app, const char *json) {
    char *video_url = json_extract_string(json, "video_url");
    char *audio_url = json_extract_string(json, "audio_url");
    char *muxed_url = json_extract_string(json, "muxed_url");
    char *ua = json_extract_string(json, "user_agent");
    bool req_audio_only = json_extract_bool(json, "audio_only", false);
    int64_t start_pos = json_extract_i64(json, "start_pos", 0);

    bool has_split = (video_url && *video_url) && (audio_url && *audio_url);
    bool has_muxed = (muxed_url && *muxed_url);
    if (!has_split && !has_muxed && !(audio_url && *audio_url)) {
        emit_error(app, "load command missing playable URL");
        free(video_url);
        free(audio_url);
        free(muxed_url);
        free(ua);
        return;
    }

    set_audio_flags(app, 0, 0, 1);
    app->stop_requested = false;
    app->pending_seek_req = 0;
    free(app->pending_audio_url);
    app->pending_audio_url = NULL;

    app->current_audio_only = app->cli_audio_only || req_audio_only || (!video_url && !has_muxed);
    (void)mpv_set_property_string(app->mpv, "user-agent", (ua && *ua) ? ua : "Mozilla/5.0");
    (void)mpv_set_property_string(app->mpv, "vid", app->current_audio_only ? "no" : "auto");

    if (start_pos > 0) {
        char start_buf[32];
        snprintf(start_buf, sizeof(start_buf), "+%lld", (long long)start_pos);
        (void)mpv_set_property_string(app->mpv, "start", start_buf);
    } else {
        (void)mpv_set_property_string(app->mpv, "start", "none");
    }

    pthread_mutex_lock(&app->stats_lock);
    app->frame_count = 0;
    app->last_stats_frames = 0;
    app->last_stats_ms = 0;
    app->load_started_ms = monotonic_ms();
    app->first_frame_sent = false;
    app->caps_event_sent = false;
    app->caps_sent_w = 0;
    app->caps_sent_h = 0;
    app->caps_sent_fps_num = 0;
    app->video_w = 0;
    app->video_h = 0;
    app->obs_vw = 0;
    app->obs_vh = 0;
    app->obs_fps = 30.0;
    app->obs_pos = 0.0;
    app->obs_dur = 0.0;
    app->obs_has_pos = false;
    pthread_mutex_unlock(&app->stats_lock);

    const char *primary_url = NULL;
    if (has_split && !app->current_audio_only) {
        primary_url = video_url;
        app->pending_audio_url = strdup(audio_url);
    } else if (app->current_audio_only && audio_url && *audio_url) {
        primary_url = audio_url;
    } else {
        primary_url = has_muxed ? muxed_url : audio_url;
    }

    int pause_flag = 0;
    set_audio_flags(app, -1, 0, -1);
    (void)mpv_set_property(app->mpv, "pause", MPV_FORMAT_FLAG, &pause_flag);

    const char *cmd[] = { "loadfile", primary_url, "replace", NULL };
    int rc = mpv_command(app->mpv, cmd);
    if (rc < 0) {
        emit_error(app, mpv_error_string(rc));
        free(app->pending_audio_url);
        app->pending_audio_url = NULL;
    }

    free(video_url);
    free(audio_url);
    free(muxed_url);
    free(ua);
}

static bool handle_line(PlayerApp *app, const char *line) {
    if (!line || !*line) {
        return true;
    }
    if (strncmp(line, "load ", 5) == 0) {
        handle_load_command(app, line + 5);
    } else if (strcmp(line, "pause") == 0) {
        int flag = 1;
        set_audio_flags(app, -1, 1, -1);
        (void)mpv_set_property(app->mpv, "pause", MPV_FORMAT_FLAG, &flag);
    } else if (strcmp(line, "resume") == 0 || strcmp(line, "play") == 0) {
        int flag = 0;
        set_audio_flags(app, -1, 0, -1);
        (void)mpv_set_property(app->mpv, "pause", MPV_FORMAT_FLAG, &flag);
    } else if (strncmp(line, "seek ", 5) == 0) {
        char *end = NULL;
        double secs = strtod(line + 5, &end);
        if (end != line + 5 && isfinite(secs) && secs >= 0.0) {
            char sec_buf[32];
            snprintf(sec_buf, sizeof(sec_buf), "%.3f", secs);
            set_audio_flags(app, -1, -1, 1);
            const char *cmd[] = { "seek", sec_buf, "absolute+exact", NULL };
            if (++app->seek_req_id == 0) ++app->seek_req_id;
            app->pending_seek_req = app->seek_req_id;
            int rc = mpv_command_async(app->mpv, app->pending_seek_req, cmd);
            if (rc < 0) {
                app->pending_seek_req = 0;
                set_audio_flags(app, -1, -1, 0);
                fprintf(stderr, "seek rejected: %s\n", mpv_error_string(rc));
            }
        }
    } else if (strcmp(line, "stop") == 0) {
        app->pending_seek_req = 0;
        app->stop_requested = true;
        set_audio_flags(app, 0, 0, 1);
        free(app->pending_audio_url);
        app->pending_audio_url = NULL;
        const char *cmd[] = { "stop", NULL };
        (void)mpv_command(app->mpv, cmd);
        emit_state(app, "stopped");
    } else if (strcmp(line, "quit") == 0) {
        app->pending_seek_req = 0;
        app->stop_requested = true;
        set_audio_flags(app, 0, 0, 1);
        return false;
    }
    return true;
}

static void process_mpv_events(PlayerApp *app) {
    for (;;) {
        mpv_event *ev = mpv_wait_event(app->mpv, 0);
        if (!ev || ev->event_id == MPV_EVENT_NONE) {
            break;
        }
        switch (ev->event_id) {
        case MPV_EVENT_COMMAND_REPLY:
            if (ev->reply_userdata != 0 && ev->reply_userdata == app->pending_seek_req) {
                app->pending_seek_req = 0;
                if (ev->error < 0) {
                    set_audio_flags(app, -1, -1, 0);
                    fprintf(stderr, "seek rejected: %s\n", mpv_error_string(ev->error));
                }
            } else if (ev->reply_userdata == 0 && ev->error < 0) {
                emit_error(app, mpv_error_string(ev->error));
            }
            break;
        case MPV_EVENT_FILE_LOADED:
            if (app->pending_audio_url && *app->pending_audio_url) {
                const char *acmd[] = { "audio-add", app->pending_audio_url, "select", NULL };
                int rc = mpv_command_async(app->mpv, 0, acmd);
                if (rc < 0) {
                    emit_error(app, mpv_error_string(rc));
                }
                free(app->pending_audio_url);
                app->pending_audio_url = NULL;
            }
            break;
        case MPV_EVENT_PLAYBACK_RESTART: {
            pthread_mutex_lock(&app->audio_lock);
            int is_paused = app->paused ? 1 : 0;
            pthread_mutex_unlock(&app->audio_lock);
            set_audio_flags(app, 1, is_paused, 0);
            emit_state(app, is_paused ? "paused" : "playing");
            break;
        }
        case MPV_EVENT_PROPERTY_CHANGE: {
            mpv_event_property *prop = (mpv_event_property *)ev->data;
            if (!prop || !prop->name) {
                break;
            }
            if (strcmp(prop->name, "pause") == 0
                && prop->format == MPV_FORMAT_FLAG && prop->data) {
                int p = *(int *)prop->data;
                set_audio_flags(app, -1, p, -1);
                pthread_mutex_lock(&app->audio_lock);
                bool active = app->playing;
                pthread_mutex_unlock(&app->audio_lock);
                if (active) {
                    emit_state(app, p ? "paused" : "playing");
                }
            } else if (strcmp(prop->name, "video-params/w") == 0
                       && prop->format == MPV_FORMAT_INT64 && prop->data) {
                int64_t v = *(int64_t *)prop->data;
                pthread_mutex_lock(&app->stats_lock);
                app->obs_vw = v > 0 ? (int)v : 0;
                pthread_mutex_unlock(&app->stats_lock);
            } else if (strcmp(prop->name, "video-params/h") == 0
                       && prop->format == MPV_FORMAT_INT64 && prop->data) {
                int64_t v = *(int64_t *)prop->data;
                pthread_mutex_lock(&app->stats_lock);
                app->obs_vh = v > 0 ? (int)v : 0;
                pthread_mutex_unlock(&app->stats_lock);
            } else if (strcmp(prop->name, "container-fps") == 0
                       && prop->format == MPV_FORMAT_DOUBLE && prop->data) {
                double f = *(double *)prop->data;
                pthread_mutex_lock(&app->stats_lock);
                app->obs_fps = (f > 0.5 && f < 240.0) ? f : 30.0;
                pthread_mutex_unlock(&app->stats_lock);
            } else if (strcmp(prop->name, "time-pos") == 0) {
                if (prop->format == MPV_FORMAT_DOUBLE && prop->data) {
                    double pos = *(double *)prop->data;
                    pthread_mutex_lock(&app->stats_lock);
                    app->obs_pos = pos;
                    app->obs_has_pos = true;
                    pthread_mutex_unlock(&app->stats_lock);
                } else if (prop->format == MPV_FORMAT_NONE) {
                    pthread_mutex_lock(&app->stats_lock);
                    app->obs_pos = 0.0;
                    app->obs_has_pos = false;
                    pthread_mutex_unlock(&app->stats_lock);
                }
            } else if (strcmp(prop->name, "duration") == 0) {
                if (prop->format == MPV_FORMAT_DOUBLE && prop->data) {
                    double dur = *(double *)prop->data;
                    pthread_mutex_lock(&app->stats_lock);
                    app->obs_dur = dur;
                    pthread_mutex_unlock(&app->stats_lock);
                } else if (prop->format == MPV_FORMAT_NONE) {
                    pthread_mutex_lock(&app->stats_lock);
                    app->obs_dur = 0.0;
                    pthread_mutex_unlock(&app->stats_lock);
                }
            }
            break;
        }
        case MPV_EVENT_END_FILE: {
            mpv_event_end_file *ef = (mpv_event_end_file *)ev->data;
            free(app->pending_audio_url);
            app->pending_audio_url = NULL;
            if (ef && ef->reason == MPV_END_FILE_REASON_EOF) {
                set_audio_flags(app, 0, 0, 1);
                pthread_mutex_lock(&app->stdout_lock);
                fputs("@yt {\"event\":\"eos\"}\n", stdout);
                fflush(stdout);
                pthread_mutex_unlock(&app->stdout_lock);
                if (app->client_fd >= 0) {
                    (void)send_socket_msg(app, CMD_EOS, NULL, 0, -1);
                }
                emit_state(app, "stopped");
            } else if (ef && ef->reason == MPV_END_FILE_REASON_ERROR) {
                set_audio_flags(app, 0, 0, 1);
                emit_error(app, mpv_error_string(ef->error));
                emit_state(app, "stopped");
            } else if (app->stop_requested) {
                app->stop_requested = false;
                set_audio_flags(app, 0, 0, 1);
            }
            break;
        }
        default:
            break;
        }
    }
}

static void emit_periodic_telemetry(PlayerApp *app) {
    int64_t now = monotonic_ms();

    pthread_mutex_lock(&app->audio_lock);
    bool is_playing = app->playing;
    bool is_paused = app->paused;
    pthread_mutex_unlock(&app->audio_lock);

    if ((is_playing || is_paused) && now - app->last_pos_ms >= 500) {
        app->last_pos_ms = now;
        double pos = 0.0, dur = 0.0;
        bool has_pos = false;
        pthread_mutex_lock(&app->stats_lock);
        has_pos = app->obs_has_pos;
        pos = app->obs_pos;
        dur = app->obs_dur;
        pthread_mutex_unlock(&app->stats_lock);
        if (has_pos) {
            int64_t pos_s = pos > 0.0 ? (int64_t)floor(pos) : 0;
            int64_t dur_s = dur > 0.0 ? (int64_t)floor(dur) : 0;
            pthread_mutex_lock(&app->stdout_lock);
            printf("@yt {\"event\":\"position\",\"position\":%lld,\"duration\":%lld}\n",
                (long long)pos_s, (long long)dur_s);
            fflush(stdout);
            pthread_mutex_unlock(&app->stdout_lock);
        }
    }

    pthread_mutex_lock(&app->stats_lock);
    if (app->last_stats_ms == 0) {
        app->last_stats_ms = now;
    } else if (now - app->last_stats_ms >= 1000) {
        uint64_t delta = app->frame_count - app->last_stats_frames;
        double dt = (double)(now - app->last_stats_ms) / 1000.0;
        uint64_t frames = app->frame_count;
        double fps = dt > 0.0 ? (double)delta / dt : 0.0;
        app->last_stats_frames = frames;
        app->last_stats_ms = now;
        bool emit = frames > 0 && is_playing && !is_paused;
        pthread_mutex_unlock(&app->stats_lock);
        if (emit) {
            pthread_mutex_lock(&app->stdout_lock);
            printf("@yt {\"event\":\"stats\",\"frames\":%llu,\"fps\":%.1f}\n",
                (unsigned long long)frames, fps);
            fflush(stdout);
            pthread_mutex_unlock(&app->stdout_lock);
        }
        return;
    }
    pthread_mutex_unlock(&app->stats_lock);
}

int main(int argc, char **argv) {
    PlayerApp app;
    memset(&app, 0, sizeof(app));
    app.obs_fps = 30.0;
    app.audio_fd = -1;
    app.drm_fd = -1;
    app.egl_dpy = EGL_NO_DISPLAY;
    app.egl_ctx = EGL_NO_CONTEXT;
    app.listen_fd = -1;
    app.client_fd = -1;
    app.wakeup_pipe[0] = app.wakeup_pipe[1] = -1;
    app.sig_pipe[0] = app.sig_pipe[1] = -1;
    app.apipe[0] = app.apipe[1] = -1;
    pthread_mutex_init(&app.slot_lock, NULL);
    pthread_mutex_init(&app.render_lock, NULL);
    pthread_cond_init(&app.render_cond, NULL);
    pthread_mutex_init(&app.audio_lock, NULL);
    pthread_mutex_init(&app.stdout_lock, NULL);
    pthread_mutex_init(&app.stats_lock, NULL);

    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--video-sock") == 0 && i + 1 < argc) {
            free(app.video_sock);
            app.video_sock = strdup(argv[++i]);
        } else if (strcmp(argv[i], "--audio-fd") == 0 && i + 1 < argc) {
            app.audio_fd = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--audio-only") == 0) {
            app.cli_audio_only = true;
        } else if (strcmp(argv[i], "--sw") == 0) {
            app.force_sw = true;
        }
    }

    signal(SIGPIPE, SIG_IGN);

    if (pipe2(app.wakeup_pipe, O_CLOEXEC | O_NONBLOCK) != 0 ||
        pipe2(app.sig_pipe, O_CLOEXEC | O_NONBLOCK) != 0 ||
        pipe2(app.apipe, O_CLOEXEC) != 0) {
        fprintf(stderr, "quack-video-player: pipe2 failed: %s\n", strerror(errno));
        return 1;
    }
    (void)fcntl(app.apipe[1], F_SETPIPE_SZ, AUDIO_PIPE_BYTES);

    g_sig_pipe_wr = app.sig_pipe[1];
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_term_signal;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);

    if (!app.cli_audio_only && app.video_sock && *app.video_sock) {
        app.listen_fd = open_video_listen_socket(app.video_sock);
        if (app.listen_fd < 0) {
            fprintf(stderr, "quack-video-player: failed to bind %s\n", app.video_sock);
            return 1;
        }
        if (app.force_sw || !init_gpu_display(&app)) {
            app.use_sw = true;
        }
    } else {
        app.use_sw = true;
    }

    app.mpv = mpv_create();
    if (!app.mpv) {
        fprintf(stderr, "quack-video-player: mpv_create failed\n");
        return 1;
    }

    char pcm_path[64];
    snprintf(pcm_path, sizeof(pcm_path), "/dev/fd/%d", app.apipe[1]);
    (void)mpv_set_option_string(app.mpv, "ao", "pcm");
    (void)mpv_set_option_string(app.mpv, "ao-pcm-file", pcm_path);
    (void)mpv_set_option_string(app.mpv, "ao-pcm-waveheader", "no");
    (void)mpv_set_option_string(app.mpv, "audio-samplerate", "44100");
    (void)mpv_set_option_string(app.mpv, "audio-channels", "stereo");
    (void)mpv_set_option_string(app.mpv, "audio-format", "s16");
    (void)mpv_set_option_string(app.mpv, "audio-buffer", "0.1");
    (void)mpv_set_option_string(app.mpv, "ytdl", "no");
    (void)mpv_set_option_string(app.mpv, "tls-verify", "yes");
    (void)mpv_set_option_string(app.mpv, "network-timeout", "10");
    (void)mpv_set_option_string(app.mpv, "demuxer-max-bytes", "32MiB");
    (void)mpv_set_option_string(app.mpv, "demuxer-max-back-bytes", "8MiB");
    (void)mpv_set_option_string(app.mpv, "keep-open", "no");

    if (app.cli_audio_only) {
        (void)mpv_set_option_string(app.mpv, "vo", "null");
        (void)mpv_set_option_string(app.mpv, "vid", "no");
    } else {
        (void)mpv_set_option_string(app.mpv, "vo", "libmpv");
        if (!app.use_sw) {
            (void)mpv_set_option_string(app.mpv, "gpu-api", "opengl");
        }
        /*
         * Software H.264 decode + Adreno FD506 OpenGL YUV->RGB + GBM/EGL DMA-BUF:
         * FFmpeg h264_v4l2m2m on qcom-venus (/dev/video7) intermittently blocks
         * core forever in poll(-1) during V4L2_DEC_CMD_STOP EOF drain after seek.
         */
        (void)mpv_set_option_string(app.mpv, "hwdec", "no");
        (void)mpv_set_option_string(app.mpv, "vd-lavc-threads", "4");
    }

    if (mpv_initialize(app.mpv) < 0) {
        fprintf(stderr, "quack-video-player: mpv_initialize failed\n");
        mpv_terminate_destroy(app.mpv);
        return 1;
    }

    (void)mpv_observe_property(app.mpv, 0, "pause", MPV_FORMAT_FLAG);
    (void)mpv_observe_property(app.mpv, 0, "video-params/w", MPV_FORMAT_INT64);
    (void)mpv_observe_property(app.mpv, 0, "video-params/h", MPV_FORMAT_INT64);
    (void)mpv_observe_property(app.mpv, 0, "container-fps", MPV_FORMAT_DOUBLE);
    (void)mpv_observe_property(app.mpv, 0, "time-pos", MPV_FORMAT_DOUBLE);
    (void)mpv_observe_property(app.mpv, 0, "duration", MPV_FORMAT_DOUBLE);
    mpv_set_wakeup_callback(app.mpv, on_mpv_wakeup, &app);

    if (!app.cli_audio_only && app.listen_fd >= 0) {
        if (pthread_create(&app.r_thr, NULL, render_thread_main, &app) == 0) {
            app.r_thr_started = true;
        }
    }
    if (pthread_create(&app.a_thr, NULL, audio_pacer_thread, &app) == 0) {
        app.a_thr_started = true;
    }

    int flags = fcntl(STDIN_FILENO, F_GETFL, 0);
    if (flags >= 0) {
        (void)fcntl(STDIN_FILENO, F_SETFL, flags | O_NONBLOCK);
    }

    pthread_mutex_lock(&app.stdout_lock);
    fputs("@yt {\"event\":\"ready\"}\n", stdout);
    fflush(stdout);
    pthread_mutex_unlock(&app.stdout_lock);

    size_t stdin_cap = 4096;
    size_t stdin_len = 0;
    char *stdin_buf = malloc(stdin_cap);
    bool running = stdin_buf != NULL;

    while (running) {
        struct pollfd pfds[3];
        pfds[0].fd = STDIN_FILENO;
        pfds[0].events = POLLIN;
        pfds[0].revents = 0;
        pfds[1].fd = app.wakeup_pipe[0];
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;
        pfds[2].fd = app.sig_pipe[0];
        pfds[2].events = POLLIN;
        pfds[2].revents = 0;

        int pr = poll(pfds, 3, 100);
        if (pr < 0 && errno == EINTR) {
            continue;
        }

        if (pfds[2].revents & POLLIN) {
            running = false;
            break;
        }

        if (pfds[1].revents & POLLIN) {
            uint8_t drain[64];
            while (read(app.wakeup_pipe[0], drain, sizeof(drain)) > 0) {}
            process_mpv_events(&app);
        }

        if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            char chunk[4096];
            for (;;) {
                ssize_t n = read(STDIN_FILENO, chunk, sizeof(chunk));
                if (n > 0) {
                    if (stdin_len + (size_t)n + 1 > stdin_cap) {
                        while (stdin_len + (size_t)n + 1 > stdin_cap) {
                            stdin_cap *= 2;
                        }
                        char *next = realloc(stdin_buf, stdin_cap);
                        if (!next) {
                            running = false;
                            break;
                        }
                        stdin_buf = next;
                    }
                    memcpy(stdin_buf + stdin_len, chunk, (size_t)n);
                    stdin_len += (size_t)n;
                    stdin_buf[stdin_len] = '\0';

                    for (;;) {
                        char *nl = memchr(stdin_buf, '\n', stdin_len);
                        if (!nl) {
                            break;
                        }
                        size_t line_len = (size_t)(nl - stdin_buf);
                        *nl = '\0';
                        while (line_len > 0 && isspace((unsigned char)stdin_buf[line_len - 1])) {
                            stdin_buf[--line_len] = '\0';
                        }
                        char *line = stdin_buf;
                        while (*line && isspace((unsigned char)*line)) {
                            ++line;
                        }
                        if (!handle_line(&app, line)) {
                            running = false;
                            break;
                        }
                        size_t rem = stdin_len - (size_t)((nl - stdin_buf) + 1);
                        memmove(stdin_buf, nl + 1, rem);
                        stdin_len = rem;
                        stdin_buf[stdin_len] = '\0';
                    }
                } else if (n == 0) {
                    running = false;
                    break;
                } else if (errno == EINTR) {
                    continue;
                } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    break;
                } else {
                    running = false;
                    break;
                }
            }
        }

        emit_periodic_telemetry(&app);
    }

    free(stdin_buf);

    /*
     * CRITICAL Track 0 shutdown order (prevents deadlock!):
     * 1. Set quitting=1 & render_stop=1 and wake render thread.
     * 2. Join render thread (frees mpv_render_context while mpv is still valid).
     * 3. Terminate mpv (closes mpv's dup of apipe[1] while a_thr drains apipe[0]).
     * 4. Close apipe[1] so audio_pacer_thread observes EOF, then join a_thr.
     * 5. Close apipe[0] and sockets.
     */
    set_audio_flags(&app, 0, 0, 1);
    pthread_mutex_lock(&app.audio_lock);
    app.quitting = true;
    pthread_mutex_unlock(&app.audio_lock);

    if (app.mpv) {
        const char *stop_cmd[] = { "stop", NULL };
        (void)mpv_command_async(app.mpv, 0, stop_cmd);
    }

    pthread_mutex_lock(&app.render_lock);
    app.render_stop = true;
    pthread_cond_signal(&app.render_cond);
    pthread_mutex_unlock(&app.render_lock);

    if (app.r_thr_started) {
        pthread_join(app.r_thr, NULL);
    }
    if (app.mpv) {
        mpv_set_wakeup_callback(app.mpv, NULL, NULL);
        mpv_terminate_destroy(app.mpv);
        app.mpv = NULL;
    }
    if (app.apipe[1] >= 0) {
        close(app.apipe[1]);
        app.apipe[1] = -1;
    }
    if (app.a_thr_started) {
        pthread_join(app.a_thr, NULL);
    }
    if (app.apipe[0] >= 0) {
        close(app.apipe[0]);
        app.apipe[0] = -1;
    }

    close_video_client(&app);
    if (app.listen_fd >= 0) {
        close(app.listen_fd);
        app.listen_fd = -1;
    }
    if (app.video_sock && *app.video_sock) {
        (void)unlink(app.video_sock);
    }
    if (app.wakeup_pipe[0] >= 0) close(app.wakeup_pipe[0]);
    if (app.wakeup_pipe[1] >= 0) close(app.wakeup_pipe[1]);
    if (app.sig_pipe[0] >= 0) close(app.sig_pipe[0]);
    if (app.sig_pipe[1] >= 0) close(app.sig_pipe[1]);
    if (app.audio_fd >= 0) close(app.audio_fd);

    free(app.pending_audio_url);
    free(app.video_sock);
    pthread_mutex_destroy(&app.slot_lock);
    pthread_mutex_destroy(&app.render_lock);
    pthread_cond_destroy(&app.render_cond);
    pthread_mutex_destroy(&app.audio_lock);
    pthread_mutex_destroy(&app.stdout_lock);
    pthread_mutex_destroy(&app.stats_lock);
    return 0;
}
