// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

#include <errno.h>
#include <stddef.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <gst/app/gstappsink.h>

typedef struct {
    GstBin parent;
    int fd;
    struct sockaddr_un peer;
    GstElement *relay;
    gint64 ts_offset;
} QuackAudioSink;

enum {
    PROP_0,
    PROP_TS_OFFSET,
};

typedef GstBinClass QuackAudioSinkClass;
G_DEFINE_TYPE(QuackAudioSink, quack_audio_sink, GST_TYPE_BIN)

static GstFlowReturn relay_sample(GstAppSink *sink, QuackAudioSink *self)
{
    GstSample *sample = gst_app_sink_pull_sample(sink);
    if (!sample)
        return GST_FLOW_EOS;

    GstMapInfo map;
    GstBuffer *buffer = gst_sample_get_buffer(sample);
    if (self->fd >= 0 && gst_buffer_map(buffer, &map, GST_MAP_READ)) {
        for (gsize offset = 0; offset < map.size;) {
            gsize count = MIN(map.size - offset, 4096);
            ssize_t sent = sendto(self->fd, map.data + offset, count, MSG_DONTWAIT,
                                  (const struct sockaddr *)&self->peer, sizeof self->peer);
            if (sent < 0 && errno == EINTR)
                continue;
            if (sent != (ssize_t)count)
                break;
            offset += count;
        }
        gst_buffer_unmap(buffer, &map);
    }
    gst_sample_unref(sample);
    return GST_FLOW_OK;
}

static void quack_audio_sink_set_property(GObject *object, guint prop_id,
                                          const GValue *value, GParamSpec *pspec)
{
    QuackAudioSink *self = (QuackAudioSink *)object;
    switch (prop_id) {
    case PROP_TS_OFFSET:
        self->ts_offset = g_value_get_int64(value);
        if (self->relay)
            g_object_set(self->relay, "ts-offset", self->ts_offset, NULL);
        break;
    default:
        G_OBJECT_WARN_INVALID_PROPERTY_ID(object, prop_id, pspec);
        break;
    }
}

static void quack_audio_sink_get_property(GObject *object, guint prop_id,
                                          GValue *value, GParamSpec *pspec)
{
    QuackAudioSink *self = (QuackAudioSink *)object;
    switch (prop_id) {
    case PROP_TS_OFFSET: {
        gint64 ts_offset = self->ts_offset;
        if (self->relay)
            g_object_get(self->relay, "ts-offset", &ts_offset, NULL);
        g_value_set_int64(value, ts_offset);
        break;
    }
    default:
        G_OBJECT_WARN_INVALID_PROPERTY_ID(object, prop_id, pspec);
        break;
    }
}

static void quack_audio_sink_finalize(GObject *object)
{
    QuackAudioSink *self = (QuackAudioSink *)object;
    g_clear_object(&self->relay);
    if (self->fd >= 0)
        close(self->fd);
    G_OBJECT_CLASS(quack_audio_sink_parent_class)->finalize(object);
}

static GstStaticPadTemplate sink_pad = GST_STATIC_PAD_TEMPLATE(
    "sink", GST_PAD_SINK, GST_PAD_ALWAYS, GST_STATIC_CAPS("audio/x-raw"));

static void quack_audio_sink_class_init(QuackAudioSinkClass *klass)
{
    GObjectClass *gobject_class = G_OBJECT_CLASS(klass);
    gobject_class->set_property = quack_audio_sink_set_property;
    gobject_class->get_property = quack_audio_sink_get_property;
    gobject_class->finalize = quack_audio_sink_finalize;
    g_object_class_install_property(
        gobject_class, PROP_TS_OFFSET,
        g_param_spec_int64("ts-offset", "TS Offset",
                           "Timestamp offset in nanoseconds",
                           G_MININT64, G_MAXINT64, 0,
                           G_PARAM_READWRITE | G_PARAM_STATIC_STRINGS));
    GstElementClass *element_class = GST_ELEMENT_CLASS(klass);
    gst_element_class_add_static_pad_template(element_class, &sink_pad);
    gst_element_class_set_static_metadata(element_class, "Quack mixer audio sink", "Sink/Audio",
                                          "Relays clocked PCM to the appliance mixer", "Project Quack");
}

static void quack_audio_sink_init(QuackAudioSink *self)
{
    self->fd = -1;
    self->relay = NULL;
    self->ts_offset = 0;
    const char *path = g_getenv("QUACK_WEB_AUDIO_SOCKET");
    if (path && path[0] == '/' && strlen(path) < sizeof self->peer.sun_path) {
        self->peer.sun_family = AF_UNIX;
        g_strlcpy(self->peer.sun_path, path, sizeof self->peer.sun_path);
        self->fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    }

    GError *error = NULL;
    // The appsink follows the pipeline clock. The Quack mixer is the only hardware sink.
    GstElement *bin = gst_parse_bin_from_description(
        "audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved"
        " ! appsink name=relay emit-signals=true enable-last-sample=false sync=true", TRUE, &error);
    if (error || !bin) {
        GST_ERROR_OBJECT(self, "could not construct the PCM sink: %s", error ? error->message : "missing element");
        g_clear_error(&error);
        g_clear_object(&bin);
        return;
    }

    self->relay = gst_bin_get_by_name(GST_BIN(bin), "relay");
    if (self->relay) {
        g_signal_connect(self->relay, "new-sample", G_CALLBACK(relay_sample), self);
        if (self->ts_offset != 0)
            g_object_set(self->relay, "ts-offset", self->ts_offset, NULL);
    }
    gst_bin_add(GST_BIN(self), bin);
    GstPad *pad = gst_element_get_static_pad(bin, "sink");
    gst_element_add_pad(GST_ELEMENT(self), gst_ghost_pad_new("sink", pad));
    gst_object_unref(pad);
}

static gboolean register_sink(GstPlugin *plugin)
{
    return gst_element_register(plugin, "quackaudiosink", GST_RANK_NONE, quack_audio_sink_get_type());
}

#define PACKAGE "quack"
GST_PLUGIN_DEFINE(GST_VERSION_MAJOR, GST_VERSION_MINOR, quackaudio, "Quack mixer audio sink",
                  register_sink, "1.0", "GPL", PACKAGE, "https://github.com/Bulkhead-Studio/quack")
