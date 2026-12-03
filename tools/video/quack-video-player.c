// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

/*
 * Minimal native GStreamer 30 fps YouTube playback helper for Project Quack.
 *
 * Links strictly against gstreamer-1.0 and gstreamer-video-1.0.
 * Reads line-buffered control commands on stdin (`load <json>`, `pause`,
 * `resume`, `seek <secs>`, `stop`, `quit`) and emits structured `@yt <json>`
 * events on stdout while streaming NV12 frames to `--video-sock` via
 * `unixfdsink` and S16LE 44.1 kHz stereo PCM to `--audio-fd` via `fdsink`.
 */

#define _POSIX_C_SOURCE 200809L

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <glib-unix.h>
#include <glib.h>
#include <gst/gst.h>
#include <gst/video/video.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef struct {
    GMainLoop *loop;
    char *video_sock;
    int audio_fd;
    bool cli_audio_only;

    GstElement *pipeline;
    guint bus_watch_id;
    guint pos_timer_id;
    guint stdin_watch_id;
    GString *stdin_buf;

    char *user_agent;
    bool current_audio_only;
    gint64 load_started_us;
    gint64 seek_pending_secs;

    GMutex stats_lock;
    guint64 frame_count;
    guint64 last_stats_frames;
    gint64 last_stats_us;
    bool first_frame_sent;
    bool caps_sent;
    int video_width;
    int video_height;
    int fps_num;
    int fps_den;
    bool buffering_paused;
} PlayerApp;

static void emit_json_escaped(const char *s) {
    putchar('"');
    if (s) {
        for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
            unsigned char c = *p;
            switch (c) {
            case '"':
                fputs("\\\"", stdout);
                break;
            case '\\':
                fputs("\\\\", stdout);
                break;
            case '\b':
                fputs("\\b", stdout);
                break;
            case '\f':
                fputs("\\f", stdout);
                break;
            case '\n':
                fputs("\\n", stdout);
                break;
            case '\r':
                fputs("\\r", stdout);
                break;
            case '\t':
                fputs("\\t", stdout);
                break;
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

static void emit_state(const char *state) {
    fputs("@yt {\"event\":\"state\",\"state\":", stdout);
    emit_json_escaped(state);
    fputs("}\n", stdout);
    fflush(stdout);
}

static void emit_error(const char *msg) {
    fputs("@yt {\"event\":\"error\",\"message\":", stdout);
    emit_json_escaped(msg ? msg : "unknown error");
    fputs("}\n", stdout);
    fflush(stdout);
}

/* Locate the start of a JSON key's value token, walking quoted strings safely. */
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

/* Extract a JSON string value for key inside a single-line JSON object. */
static char *json_extract_string(const char *json, const char *key) {
    const char *after = find_json_value(json, key);
    if (!after || strncmp(after, "null", 4) == 0 || *after != '"') {
        return NULL;
    }
    ++after;
    GString *out = g_string_new(NULL);
    while (*after && *after != '"') {
        if (*after == '\\' && after[1]) {
            ++after;
            switch (*after) {
            case '"':
                g_string_append_c(out, '"');
                break;
            case '\\':
                g_string_append_c(out, '\\');
                break;
            case '/':
                g_string_append_c(out, '/');
                break;
            case 'b':
                g_string_append_c(out, '\b');
                break;
            case 'f':
                g_string_append_c(out, '\f');
                break;
            case 'n':
                g_string_append_c(out, '\n');
                break;
            case 'r':
                g_string_append_c(out, '\r');
                break;
            case 't':
                g_string_append_c(out, '\t');
                break;
            default:
                g_string_append_c(out, *after);
                break;
            }
        } else {
            g_string_append_c(out, *after);
        }
        ++after;
    }
    return g_string_free(out, FALSE);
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

static gint64 json_extract_i64(const char *json, const char *key, gint64 def_val) {
    const char *p = find_json_value(json, key);
    if (!p || (*p != '-' && !isdigit((unsigned char)*p))) {
        return def_val;
    }
    char *end = NULL;
    long long v = strtoll(p, &end, 10);
    if (end == p) {
        return def_val;
    }
    return (gint64)v;
}

static GstPadProbeReturn unixfdsink_allocation_probe(
    GstPad *pad, GstPadProbeInfo *info, gpointer user_data) {
    (void)pad;
    (void)user_data;
    GstQuery *query = GST_PAD_PROBE_INFO_QUERY(info);
    if (query && GST_QUERY_TYPE(query) == GST_QUERY_ALLOCATION) {
        gst_query_add_allocation_meta(query, GST_VIDEO_META_API_TYPE, NULL);
    }
    return GST_PAD_PROBE_OK;
}

static GstPadProbeReturn on_video_sink_pad_probe(
    GstPad *pad, GstPadProbeInfo *info, gpointer user_data) {
    PlayerApp *app = (PlayerApp *)user_data;
    if (!app) {
        return GST_PAD_PROBE_OK;
    }

    if (GST_PAD_PROBE_INFO_TYPE(info) & GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM) {
        GstEvent *ev = GST_PAD_PROBE_INFO_EVENT(info);
        if (ev && GST_EVENT_TYPE(ev) == GST_EVENT_CAPS) {
            GstCaps *caps = NULL;
            gst_event_parse_caps(ev, &caps);
            if (caps) {
                GstVideoInfo vinfo;
                if (gst_video_info_from_caps(&vinfo, caps)) {
                    g_mutex_lock(&app->stats_lock);
                    app->video_width = GST_VIDEO_INFO_WIDTH(&vinfo);
                    app->video_height = GST_VIDEO_INFO_HEIGHT(&vinfo);
                    app->fps_num = GST_VIDEO_INFO_FPS_N(&vinfo);
                    app->fps_den = GST_VIDEO_INFO_FPS_D(&vinfo);
                    bool should_emit = !app->caps_sent;
                    app->caps_sent = true;
                    int w = app->video_width;
                    int h = app->video_height;
                    int fn = app->fps_num;
                    int fd = app->fps_den;
                    g_mutex_unlock(&app->stats_lock);
                    if (should_emit) {
                        printf(
                            "@yt {\"event\":\"caps\",\"width\":%d,\"height\":%d,\"fps_num\":%d,\"fps_den\":%d}\n",
                            w, h, fn, fd > 0 ? fd : 1);
                        fflush(stdout);
                    }
                }
            }
        }
        return GST_PAD_PROBE_OK;
    }

    if (GST_PAD_PROBE_INFO_TYPE(info) & GST_PAD_PROBE_TYPE_BUFFER) {
        gint64 now_us = g_get_monotonic_time();
        bool emit_first = false;
        int w = 0;
        int h = 0;
        gint64 latency_ms = 0;

        g_mutex_lock(&app->stats_lock);
        app->frame_count += 1;
        if (!app->first_frame_sent) {
            app->first_frame_sent = true;
            app->last_stats_us = now_us;
            app->last_stats_frames = 0;
            emit_first = true;
            w = app->video_width;
            h = app->video_height;
            if (app->load_started_us > 0) {
                latency_ms = (now_us - app->load_started_us) / 1000;
            }
            if ((w <= 0 || h <= 0) && pad) {
                GstCaps *cur = gst_pad_get_current_caps(pad);
                if (cur) {
                    GstVideoInfo vinfo;
                    if (gst_video_info_from_caps(&vinfo, cur)) {
                        w = GST_VIDEO_INFO_WIDTH(&vinfo);
                        h = GST_VIDEO_INFO_HEIGHT(&vinfo);
                        app->video_width = w;
                        app->video_height = h;
                    }
                    gst_caps_unref(cur);
                }
            }
        }
        g_mutex_unlock(&app->stats_lock);

        if (emit_first) {
            printf(
                "@yt {\"event\":\"first_frame\",\"width\":%d,\"height\":%d,\"latency_ms\":%" G_GINT64_FORMAT "}\n",
                w, h, latency_ms);
            fflush(stdout);
        }
    }

    return GST_PAD_PROBE_OK;
}

static void on_source_setup(GstElement *bin, GstElement *source, gpointer user_data) {
    (void)bin;
    const char *ua = (const char *)user_data;
    if (!source) {
        return;
    }
    GObjectClass *klass = G_OBJECT_GET_CLASS(source);
    if (ua && *ua && g_object_class_find_property(klass, "user-agent")) {
        g_object_set(source, "user-agent", ua, NULL);
    }
    if (g_object_class_find_property(klass, "timeout")) {
        g_object_set(source, "timeout", (guint)10, NULL);
    }
    if (g_object_class_find_property(klass, "ssl-strict")) {
        g_object_set(source, "ssl-strict", TRUE, NULL);
    }
    if (g_object_class_find_property(klass, "compress")) {
        g_object_set(source, "compress", TRUE, NULL);
    }
}

typedef struct {
    GstElement *target_sink;
    const char *media_prefix;
} DecodePadCtx;

static void on_decode_pad_added(GstElement *src, GstPad *new_pad, gpointer user_data) {
    (void)src;
    DecodePadCtx *ctx = (DecodePadCtx *)user_data;
    if (!ctx || !ctx->target_sink || !new_pad) {
        return;
    }
    GstPad *sink_pad = gst_element_get_static_pad(ctx->target_sink, "sink");
    if (!sink_pad || gst_pad_is_linked(sink_pad)) {
        if (sink_pad) {
            gst_object_unref(sink_pad);
        }
        return;
    }
    GstCaps *caps = gst_pad_get_current_caps(new_pad);
    if (!caps) {
        caps = gst_pad_query_caps(new_pad, NULL);
    }
    if (!caps || gst_caps_is_empty(caps)) {
        if (caps) {
            gst_caps_unref(caps);
        }
        gst_object_unref(sink_pad);
        return;
    }
    GstStructure *st = gst_caps_get_structure(caps, 0);
    const char *name = st ? gst_structure_get_name(st) : "";
    bool matches = g_str_has_prefix(name, ctx->media_prefix);
    gst_caps_unref(caps);

    if (matches) {
        GstPadLinkReturn ret = gst_pad_link(new_pad, sink_pad);
        if (GST_PAD_LINK_FAILED(ret)) {
            g_printerr("quack-video-player: pad link failed for %s: %d\n", ctx->media_prefix, ret);
        }
    }
    gst_object_unref(sink_pad);
}

static GstElement *build_audio_sink_bin(int audio_fd) {
    GstElement *bin = gst_bin_new("quack-audio-bin");
    GstElement *conv = gst_element_factory_make("audioconvert", "aconv");
    GstElement *resamp = gst_element_factory_make("audioresample", "aresamp");
    GstElement *capsfilter = gst_element_factory_make("capsfilter", "acaps");
    GstElement *sink = audio_fd >= 0
        ? gst_element_factory_make("fdsink", "afdsink")
        : gst_element_factory_make("fakesink", "afakesink");

    if (!bin || !conv || !resamp || !capsfilter || !sink) {
        if (bin) gst_object_unref(bin);
        if (conv) gst_object_unref(conv);
        if (resamp) gst_object_unref(resamp);
        if (capsfilter) gst_object_unref(capsfilter);
        if (sink) gst_object_unref(sink);
        return NULL;
    }

    GstCaps *caps = gst_caps_from_string("audio/x-raw,format=S16LE,rate=44100,channels=2");
    g_object_set(capsfilter, "caps", caps, NULL);
    gst_caps_unref(caps);

    if (audio_fd >= 0) {
        g_object_set(sink, "fd", audio_fd, "sync", TRUE, NULL);
    } else {
        g_object_set(sink, "sync", TRUE, NULL);
    }

    gst_bin_add_many(GST_BIN(bin), conv, resamp, capsfilter, sink, NULL);
    if (!gst_element_link_many(conv, resamp, capsfilter, sink, NULL)) {
        gst_object_unref(bin);
        return NULL;
    }

    GstPad *ghost_target = gst_element_get_static_pad(conv, "sink");
    GstPad *ghost = gst_ghost_pad_new("sink", ghost_target);
    gst_object_unref(ghost_target);
    gst_element_add_pad(bin, ghost);
    return bin;
}

static GstElement *build_video_sink_bin(PlayerApp *app) {
    if (app->current_audio_only || !app->video_sock || !*app->video_sock) {
        GstElement *fake = gst_element_factory_make("fakesink", "vfakesink");
        if (fake) {
            g_object_set(fake, "sync", TRUE, NULL);
        }
        return fake;
    }

    GstElement *bin = gst_bin_new("quack-video-bin");
    GstElement *conv = gst_element_factory_make("videoconvert", "vconv");
    GstElement *capsfilter = gst_element_factory_make("capsfilter", "vcaps");
    GstElement *sink = gst_element_factory_make("unixfdsink", "vunixsink");

    if (!bin || !conv || !capsfilter || !sink) {
        if (bin) gst_object_unref(bin);
        if (conv) gst_object_unref(conv);
        if (capsfilter) gst_object_unref(capsfilter);
        if (sink) gst_object_unref(sink);
        return NULL;
    }

    GstCaps *caps = gst_caps_from_string("video/x-raw,format=NV12");
    g_object_set(capsfilter, "caps", caps, NULL);
    gst_caps_unref(caps);

    g_object_set(sink, "socket-path", app->video_sock, "sync", TRUE, NULL);

    GstPad *sink_pad = gst_element_get_static_pad(sink, "sink");
    if (sink_pad) {
        gst_pad_add_probe(
            sink_pad,
            GST_PAD_PROBE_TYPE_QUERY_DOWNSTREAM,
            unixfdsink_allocation_probe,
            NULL,
            NULL);
        gst_pad_add_probe(
            sink_pad,
            GST_PAD_PROBE_TYPE_BUFFER | GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM,
            on_video_sink_pad_probe,
            app,
            NULL);
        gst_object_unref(sink_pad);
    }

    gst_bin_add_many(GST_BIN(bin), conv, capsfilter, sink, NULL);
    if (!gst_element_link_many(conv, capsfilter, sink, NULL)) {
        gst_object_unref(bin);
        return NULL;
    }

    GstPad *ghost_target = gst_element_get_static_pad(conv, "sink");
    GstPad *ghost = gst_ghost_pad_new("sink", ghost_target);
    gst_object_unref(ghost_target);
    gst_element_add_pad(bin, ghost);
    return bin;
}

static void free_pad_ctx(gpointer data, GClosure *closure) {
    (void)closure;
    g_free(data);
}

static void teardown_pipeline(PlayerApp *app, bool emit_stopped) {
    if (app->pos_timer_id > 0) {
        g_source_remove(app->pos_timer_id);
        app->pos_timer_id = 0;
    }
    if (app->bus_watch_id > 0) {
        g_source_remove(app->bus_watch_id);
        app->bus_watch_id = 0;
    }
    if (app->pipeline) {
        gst_element_send_event(app->pipeline, gst_event_new_flush_start());
        gst_element_set_state(app->pipeline, GST_STATE_NULL);
        gst_object_unref(app->pipeline);
        app->pipeline = NULL;
    }
    if (app->video_sock && *app->video_sock) {
        (void)unlink(app->video_sock);
    }
    g_free(app->user_agent);
    app->user_agent = NULL;
    app->buffering_paused = false;
    app->seek_pending_secs = -1;

    if (emit_stopped) {
        emit_state("stopped");
    }
}

static gboolean on_position_tick(gpointer user_data) {
    PlayerApp *app = (PlayerApp *)user_data;
    if (!app || !app->pipeline) {
        return G_SOURCE_REMOVE;
    }

    GstState cur = GST_STATE_NULL;
    GstState pend = GST_STATE_VOID_PENDING;
    gst_element_get_state(app->pipeline, &cur, &pend, 0);

    gint64 pos_ns = 0;
    gint64 dur_ns = 0;
    if (gst_element_query_position(app->pipeline, GST_FORMAT_TIME, &pos_ns)) {
        (void)gst_element_query_duration(app->pipeline, GST_FORMAT_TIME, &dur_ns);
        gint64 pos_s = pos_ns / GST_SECOND;
        gint64 dur_s = dur_ns > 0 ? dur_ns / GST_SECOND : 0;
        printf(
            "@yt {\"event\":\"position\",\"position\":%" G_GINT64_FORMAT ",\"duration\":%" G_GINT64_FORMAT "}\n",
            pos_s < 0 ? 0 : pos_s,
            dur_s < 0 ? 0 : dur_s);
        fflush(stdout);
    }

    gint64 now_us = g_get_monotonic_time();
    bool emit_stats = false;
    guint64 frames = 0;
    double fps = 0.0;
    g_mutex_lock(&app->stats_lock);
    if (app->last_stats_us == 0) {
        app->last_stats_us = now_us;
    } else if (now_us - app->last_stats_us >= 1000000) {
        guint64 delta_frames = app->frame_count - app->last_stats_frames;
        double dt = (double)(now_us - app->last_stats_us) / 1000000.0;
        frames = app->frame_count;
        fps = dt > 0.0 ? (double)delta_frames / dt : 0.0;
        app->last_stats_frames = app->frame_count;
        app->last_stats_us = now_us;
        emit_stats = frames > 0 && cur == GST_STATE_PLAYING;
    }
    g_mutex_unlock(&app->stats_lock);
    if (emit_stats) {
        printf("@yt {\"event\":\"stats\",\"frames\":%" G_GUINT64_FORMAT ",\"fps\":%.1f}\n", frames, fps);
        fflush(stdout);
    }

    return G_SOURCE_CONTINUE;
}

static gboolean on_bus_message(GstBus *bus, GstMessage *msg, gpointer user_data) {
    (void)bus;
    PlayerApp *app = (PlayerApp *)user_data;
    if (!app || !app->pipeline) {
        return TRUE;
    }

    switch (GST_MESSAGE_TYPE(msg)) {
    case GST_MESSAGE_ERROR: {
        GError *err = NULL;
        gchar *dbg = NULL;
        gst_message_parse_error(msg, &err, &dbg);
        emit_error(err ? err->message : "gstreamer playback error");
        g_clear_error(&err);
        g_free(dbg);
        teardown_pipeline(app, true);
        break;
    }
    case GST_MESSAGE_EOS:
        fputs("@yt {\"event\":\"eos\"}\n", stdout);
        fflush(stdout);
        teardown_pipeline(app, true);
        break;
    case GST_MESSAGE_ASYNC_DONE:
        if (app->seek_pending_secs >= 0) {
            gint64 target = app->seek_pending_secs;
            app->seek_pending_secs = -1;
            gst_element_seek_simple(
                app->pipeline,
                GST_FORMAT_TIME,
                GST_SEEK_FLAG_FLUSH | GST_SEEK_FLAG_KEY_UNIT,
                target * GST_SECOND);
        }
        break;
    case GST_MESSAGE_STATE_CHANGED:
        if (GST_MESSAGE_SRC(msg) == GST_OBJECT(app->pipeline)) {
            GstState old_s, new_s, pend_s;
            gst_message_parse_state_changed(msg, &old_s, &new_s, &pend_s);
            if (new_s == GST_STATE_PLAYING && old_s != GST_STATE_PLAYING) {
                emit_state("playing");
            } else if (new_s == GST_STATE_PAUSED && old_s == GST_STATE_PLAYING && !app->buffering_paused) {
                emit_state("paused");
            }
        }
        break;
    case GST_MESSAGE_BUFFERING: {
        gint percent = 100;
        gst_message_parse_buffering(msg, &percent);
        /* Only pause during initial preroll before first frame or on empty buffer, never oscillate at 30fps. */
        g_mutex_lock(&app->stats_lock);
        bool started = app->first_frame_sent;
        g_mutex_unlock(&app->stats_lock);
        if (!started && percent < 100) {
            if (!app->buffering_paused) {
                app->buffering_paused = true;
                gst_element_set_state(app->pipeline, GST_STATE_PAUSED);
            }
        } else if (percent >= 100 && app->buffering_paused) {
            app->buffering_paused = false;
            gst_element_set_state(app->pipeline, GST_STATE_PLAYING);
        }
        break;
    }
    default:
        break;
    }
    return TRUE;
}

static void handle_load_command(PlayerApp *app, const char *json) {
    char *video_url = json_extract_string(json, "video_url");
    char *audio_url = json_extract_string(json, "audio_url");
    char *muxed_url = json_extract_string(json, "muxed_url");
    char *ua = json_extract_string(json, "user_agent");
    bool req_audio_only = json_extract_bool(json, "audio_only", false);
    gint64 start_pos = json_extract_i64(json, "start_pos", 0);

    bool has_split = (video_url && *video_url) && (audio_url && *audio_url);
    bool has_muxed = (muxed_url && *muxed_url);
    if (!has_split && !has_muxed && !(audio_url && *audio_url)) {
        emit_error("load command missing playable URL");
        g_free(video_url);
        g_free(audio_url);
        g_free(muxed_url);
        g_free(ua);
        return;
    }

    teardown_pipeline(app, false);
    if (app->video_sock && *app->video_sock) {
        (void)unlink(app->video_sock);
    }

    app->current_audio_only = app->cli_audio_only || req_audio_only || (!video_url && !has_muxed);
    app->user_agent = ua ? ua : g_strdup("Mozilla/5.0");
    app->load_started_us = g_get_monotonic_time();
    app->seek_pending_secs = start_pos > 0 ? start_pos : -1;

    g_mutex_lock(&app->stats_lock);
    app->frame_count = 0;
    app->last_stats_frames = 0;
    app->last_stats_us = 0;
    app->first_frame_sent = false;
    app->caps_sent = false;
    app->video_width = 0;
    app->video_height = 0;
    app->fps_num = 0;
    app->fps_den = 1;
    g_mutex_unlock(&app->stats_lock);

    GstElement *pipeline = NULL;
    if (has_split && !app->current_audio_only) {
        pipeline = gst_pipeline_new("quack-yt-split");
        GstElement *vsrc = gst_element_factory_make("uridecodebin", "vsrc");
        GstElement *vq = gst_element_factory_make("queue", "vq");
        GstElement *vsink = build_video_sink_bin(app);
        GstElement *asrc = gst_element_factory_make("uridecodebin", "asrc");
        GstElement *aq = gst_element_factory_make("queue", "aq");
        GstElement *asink = build_audio_sink_bin(app->audio_fd);

        if (!pipeline || !vsrc || !vq || !vsink || !asrc || !aq || !asink) {
            emit_error("failed to create GStreamer split pipeline elements");
            if (pipeline) gst_object_unref(pipeline);
            if (vsrc) gst_object_unref(vsrc);
            if (vq) gst_object_unref(vq);
            if (vsink) gst_object_unref(vsink);
            if (asrc) gst_object_unref(asrc);
            if (aq) gst_object_unref(aq);
            if (asink) gst_object_unref(asink);
            g_free(video_url);
            g_free(audio_url);
            g_free(muxed_url);
            return;
        }

        g_object_set(vsrc, "uri", video_url, "buffer-duration", (gint64)(4000 * GST_MSECOND), NULL);
        g_object_set(asrc, "uri", audio_url, "buffer-duration", (gint64)(4000 * GST_MSECOND), NULL);
        g_object_set(vq, "max-size-buffers", (guint)0, "max-size-bytes", (guint)(16 * 1024 * 1024),
            "max-size-time", (guint64)(4 * GST_SECOND), NULL);
        g_object_set(aq, "max-size-buffers", (guint)0, "max-size-bytes", (guint)(4 * 1024 * 1024),
            "max-size-time", (guint64)(4 * GST_SECOND), NULL);

        g_signal_connect(vsrc, "source-setup", G_CALLBACK(on_source_setup), app->user_agent);
        g_signal_connect(asrc, "source-setup", G_CALLBACK(on_source_setup), app->user_agent);

        DecodePadCtx *vctx = g_new0(DecodePadCtx, 1);
        vctx->target_sink = vq;
        vctx->media_prefix = "video/";
        g_signal_connect_data(vsrc, "pad-added", G_CALLBACK(on_decode_pad_added), vctx, free_pad_ctx, 0);

        DecodePadCtx *actx = g_new0(DecodePadCtx, 1);
        actx->target_sink = aq;
        actx->media_prefix = "audio/";
        g_signal_connect_data(asrc, "pad-added", G_CALLBACK(on_decode_pad_added), actx, free_pad_ctx, 0);

        gst_bin_add_many(GST_BIN(pipeline), vsrc, vq, vsink, asrc, aq, asink, NULL);
        if (!gst_element_link(vq, vsink) || !gst_element_link(aq, asink)) {
            emit_error("failed to link GStreamer split queues and sinks");
            gst_object_unref(pipeline);
            g_free(video_url);
            g_free(audio_url);
            g_free(muxed_url);
            return;
        }
    } else {
        const char *uri = (app->current_audio_only && audio_url && *audio_url) ? audio_url : muxed_url;
        if (!uri || !*uri) {
            uri = audio_url;
        }
        pipeline = gst_element_factory_make("playbin", "quack-yt-muxed");
        GstElement *asink = build_audio_sink_bin(app->audio_fd);
        GstElement *vsink = build_video_sink_bin(app);
        if (!pipeline || !asink || !vsink) {
            emit_error("failed to create GStreamer playbin pipeline");
            if (pipeline) gst_object_unref(pipeline);
            if (asink) gst_object_unref(asink);
            if (vsink) gst_object_unref(vsink);
            g_free(video_url);
            g_free(audio_url);
            g_free(muxed_url);
            return;
        }

        g_object_set(pipeline,
            "uri", uri,
            "buffer-duration", (gint64)(4000 * GST_MSECOND),
            "audio-sink", asink,
            "video-sink", vsink,
            NULL);
        if (app->current_audio_only) {
            guint flags = 0;
            g_object_get(pipeline, "flags", &flags, NULL);
            flags &= ~0x00000001u; /* GST_PLAY_FLAG_VIDEO */
            g_object_set(pipeline, "flags", flags, NULL);
        }
        g_signal_connect(pipeline, "source-setup", G_CALLBACK(on_source_setup), app->user_agent);
    }

    g_free(video_url);
    g_free(audio_url);
    g_free(muxed_url);

    app->pipeline = pipeline;
    GstBus *bus = gst_element_get_bus(pipeline);
    app->bus_watch_id = gst_bus_add_watch(bus, on_bus_message, app);
    gst_object_unref(bus);

    app->pos_timer_id = g_timeout_add(500, on_position_tick, app);

    GstStateChangeReturn ret = gst_element_set_state(pipeline, GST_STATE_PLAYING);
    if (ret == GST_STATE_CHANGE_FAILURE) {
        emit_error("failed to transition GStreamer pipeline to PLAYING");
        teardown_pipeline(app, true);
    }
}

static void handle_line(PlayerApp *app, const char *line) {
    if (!line || !*line) {
        return;
    }
    if (g_str_has_prefix(line, "load ")) {
        handle_load_command(app, line + 5);
    } else if (strcmp(line, "pause") == 0) {
        if (app->pipeline) {
            app->buffering_paused = false;
            gst_element_set_state(app->pipeline, GST_STATE_PAUSED);
        }
    } else if (strcmp(line, "resume") == 0 || strcmp(line, "play") == 0) {
        if (app->pipeline) {
            app->buffering_paused = false;
            gst_element_set_state(app->pipeline, GST_STATE_PLAYING);
        }
    } else if (g_str_has_prefix(line, "seek ")) {
        if (app->pipeline) {
            char *end = NULL;
            double secs = g_ascii_strtod(line + 5, &end);
            if (end != line + 5 && isfinite(secs) && secs >= 0.0) {
                gint64 target_ns = (gint64)(secs * (double)GST_SECOND);
                gst_element_seek_simple(
                    app->pipeline,
                    GST_FORMAT_TIME,
                    GST_SEEK_FLAG_FLUSH | GST_SEEK_FLAG_KEY_UNIT,
                    target_ns);
            }
        }
    } else if (strcmp(line, "stop") == 0) {
        teardown_pipeline(app, true);
    } else if (strcmp(line, "quit") == 0) {
        teardown_pipeline(app, true);
        if (app->loop) {
            g_main_loop_quit(app->loop);
        }
    }
}

static gboolean on_stdin_ready(gint fd, GIOCondition cond, gpointer user_data) {
    (void)cond;
    PlayerApp *app = (PlayerApp *)user_data;
    char buf[4096];
    for (;;) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n > 0) {
            g_string_append_len(app->stdin_buf, buf, (gssize)n);
            for (;;) {
                char *nl = memchr(app->stdin_buf->str, '\n', app->stdin_buf->len);
                if (!nl) {
                    break;
                }
                size_t line_len = (size_t)(nl - app->stdin_buf->str);
                char *line = g_strndup(app->stdin_buf->str, line_len);
                g_string_erase(app->stdin_buf, 0, (gssize)(line_len + 1));
                g_strstrip(line);
                handle_line(app, line);
                g_free(line);
            }
        } else if (n == 0) {
            teardown_pipeline(app, true);
            if (app->loop) {
                g_main_loop_quit(app->loop);
            }
            return G_SOURCE_REMOVE;
        } else if (errno == EINTR) {
            continue;
        } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
            break;
        } else {
            teardown_pipeline(app, true);
            if (app->loop) {
                g_main_loop_quit(app->loop);
            }
            return G_SOURCE_REMOVE;
        }
    }
    return G_SOURCE_CONTINUE;
}

int main(int argc, char **argv) {
    PlayerApp app = {0};
    app.audio_fd = -1;
    app.seek_pending_secs = -1;
    app.stdin_buf = g_string_new(NULL);
    g_mutex_init(&app.stats_lock);

    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--video-sock") == 0 && i + 1 < argc) {
            app.video_sock = g_strdup(argv[++i]);
        } else if (strcmp(argv[i], "--audio-fd") == 0 && i + 1 < argc) {
            app.audio_fd = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--audio-only") == 0) {
            app.cli_audio_only = true;
        }
    }

    gst_init(&argc, &argv);
    app.loop = g_main_loop_new(NULL, FALSE);

    int flags = fcntl(STDIN_FILENO, F_GETFL, 0);
    if (flags >= 0) {
        (void)fcntl(STDIN_FILENO, F_SETFL, flags | O_NONBLOCK);
    }
    app.stdin_watch_id = g_unix_fd_add(STDIN_FILENO, G_IO_IN | G_IO_HUP | G_IO_ERR, on_stdin_ready, &app);

    fputs("@yt {\"event\":\"ready\"}\n", stdout);
    fflush(stdout);

    g_main_loop_run(app.loop);

    teardown_pipeline(&app, false);
    if (app.stdin_watch_id > 0) {
        g_source_remove(app.stdin_watch_id);
    }
    g_main_loop_unref(app.loop);
    g_string_free(app.stdin_buf, TRUE);
    g_free(app.video_sock);
    g_mutex_clear(&app.stats_lock);
    return 0;
}
