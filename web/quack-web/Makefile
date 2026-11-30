# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Builds quack-web natively on the device (or in an arm64 root with libwpewebkit-2.0-dev).

PKG_CONFIG ?= pkg-config
GST_PKGS := gstreamer-app-1.0
PKGS := wpe-webkit-2.0 wpe-platform-2.0 gio-unix-2.0 gbm egl glesv2 libdrm libpng
CFLAGS ?= -O2 -g
CFLAGS += -std=gnu11 -Wall -Wextra -Wno-unused-parameter $(shell $(PKG_CONFIG) --cflags $(PKGS))
LDLIBS += $(shell $(PKG_CONFIG) --libs $(PKGS)) -lm

SRCS := main.c hc-platform.c snapshot.c
OBJS := $(SRCS:.c=.o)

all: quack-web libgstquackaudio.so

libgstquackaudio.so: quack-audiosink.c
	$(CC) $(CPPFLAGS) $(CFLAGS) $(shell $(PKG_CONFIG) --cflags $(GST_PKGS)) -shared -fPIC $(LDFLAGS) -o $@ $< $(shell $(PKG_CONFIG) --libs $(GST_PKGS))

quack-web: $(OBJS)
	$(CC) $(LDFLAGS) -o $@ $(OBJS) $(LDLIBS)

%.o: %.c hc-platform.h protocol.h snapshot.h canvas_harness.h
	$(CC) $(CFLAGS) -c -o $@ $<

clean:
	rm -f quack-web libgstquackaudio.so $(OBJS)

.PHONY: all clean
