// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! 0 dB automated media pipeline E2E tests for AirPlay mirroring (`unixfdsink` IPC + CPU NV12
//! decode) and AirPlay/Camera GStreamer & ffmpeg argument builders.

#[cfg(all(target_os = "linux", not(feature = "gpu")))]
mod mirror_ipc_e2e {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use quack::ui::mirror_video::{
        CMD_CAPS, CMD_NEW_BUFFER, CMD_RELEASE_BUFFER, GST_FORMAT_NV12, Mirror,
    };

    struct TempSocketDir(PathBuf);

    impl TempSocketDir {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "quack-media-e2e-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp socket dir");
            Self(dir)
        }

        fn socket_path(&self) -> PathBuf {
            self.0.join("video.sock")
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Encode RGB `[r, g, b]` in `(0..=255)` to BT.709 narrow-range `(Y, U, V)`.
    fn rgb_to_bt709_narrow(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let rf = r as f32 / 255.0;
        let gf = g as f32 / 255.0;
        let bf = b as f32 / 255.0;
        let yn = 0.2126 * rf + 0.7152 * gf + 0.0722 * bf;
        let y = (16.0 + 219.0 * yn).round().clamp(16.0, 235.0) as u8;
        let u = (128.0 + 224.0 * ((bf - yn) / 1.8556))
            .round()
            .clamp(16.0, 240.0) as u8;
        let v = (128.0 + 224.0 * ((rf - yn) / 1.5748))
            .round()
            .clamp(16.0, 240.0) as u8;
        (y, u, v)
    }

    /// Build a `width x height` NV12 memfd containing 4 vertical color bars.
    fn make_nv12_bars_memfd(width: u32, height: u32, bars: [(u8, u8, u8); 4]) -> (OwnedFd, usize) {
        let w = width as usize;
        let h = height as usize;
        let y_size = w * h;
        let uv_size = w * (h / 2);
        let total = y_size + uv_size;
        let mut buf = vec![0u8; total];

        let bar_yuv = bars.map(|(r, g, b)| rgb_to_bt709_narrow(r, g, b));
        let bar_w = w / 4;

        for row in 0..h {
            for col in 0..w {
                let bar_idx = (col / bar_w).min(3);
                buf[row * w + col] = bar_yuv[bar_idx].0;
            }
        }
        for row in 0..(h / 2) {
            for pair in 0..(w / 2) {
                let col = pair * 2;
                let bar_idx = (col / bar_w).min(3);
                let idx = y_size + row * w + col;
                buf[idx] = bar_yuv[bar_idx].1;
                buf[idx + 1] = bar_yuv[bar_idx].2;
            }
        }

        let name = CString::new("quack-nv12-e2e").unwrap();
        // SAFETY: `name` is a valid NUL-terminated string; returns a new owned memfd or -1.
        let raw_fd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0, "memfd_create failed");
        // SAFETY: `raw_fd` is a valid newly created fd owned here.
        let mut file = unsafe { File::from_raw_fd(raw_fd as i32) };
        file.write_all(&buf).expect("write memfd NV12 frame");
        (file.into(), total)
    }

    fn build_new_buffer_payload(id: u64, mem_size: u64, width: u32, height: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&[0u8; 40]); // pts, dts, duration, offset, offset_end
        p.extend_from_slice(&0u32.to_le_bytes()); // flags
        p.push(0); // MEMORY_TYPE_DEFAULT (SHM/memfd)
        p.push(1); // n_memory
        p.extend_from_slice(&1u16.to_le_bytes()); // n_meta
        // GstMemory: size then offset
        p.extend_from_slice(&mem_size.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());

        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        body.extend_from_slice(&GST_FORMAT_NV12.to_le_bytes());
        body.extend_from_slice(&(width as i32).to_le_bytes());
        body.extend_from_slice(&(height as i32).to_le_bytes());
        body.extend_from_slice(&2i32.to_le_bytes()); // n_planes
        body.extend_from_slice(&0u64.to_le_bytes()); // plane 0 offset
        body.extend_from_slice(&(u64::from(width) * u64::from(height)).to_le_bytes()); // plane 1 offset
        body.extend_from_slice(&(width as i32).to_le_bytes()); // plane 0 stride
        body.extend_from_slice(&(width as i32).to_le_bytes()); // plane 1 stride

        let name = b"GstVideoMeta";
        let total = 8 + name.len() + 2 + body.len();
        p.extend_from_slice(&(total as u32).to_le_bytes());
        p.extend_from_slice(&(name.len() as u32).to_le_bytes());
        p.extend_from_slice(name);
        p.push(0); // NUL
        p.push(0); // version
        p.extend_from_slice(&body);
        p
    }

    fn send_packet_with_fds(stream: &mut UnixStream, kind: u32, payload: &[u8], fds: &[OwnedFd]) {
        let mut head = [0u8; 8];
        head[0..4].copy_from_slice(&kind.to_le_bytes());
        head[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());

        if fds.is_empty() {
            stream.write_all(&head).expect("write packet head");
            stream.write_all(payload).expect("write packet payload");
            return;
        }

        let raw_fds: Vec<i32> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        let mut iov = [
            libc::iovec {
                iov_base: head.as_mut_ptr().cast(),
                iov_len: head.len(),
            },
            libc::iovec {
                iov_base: payload.as_ptr().cast_mut().cast(),
                iov_len: payload.len(),
            },
        ];
        // SAFETY: allocate properly aligned control buffer sized for `raw_fds`.
        let cmsg_space = unsafe { libc::CMSG_SPACE((raw_fds.len() * 4) as u32) } as usize;
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(8)];
        // SAFETY: valid `msghdr` with `SCM_RIGHTS` carrying `raw_fds` over connected UnixStream.
        let sent = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = iov.as_mut_ptr();
            msg.msg_iovlen = 2;
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_space as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null());
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN((raw_fds.len() * 4) as u32) as _;
            std::ptr::copy_nonoverlapping(
                raw_fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                raw_fds.len() * 4,
            );
            libc::sendmsg(stream.as_raw_fd(), &msg, 0)
        };
        assert_eq!(
            sent as usize,
            head.len() + payload.len(),
            "sendmsg short write"
        );
    }

    fn read_release_id(stream: &mut UnixStream) -> u64 {
        let mut msg = [0u8; 16];
        stream.read_exact(&mut msg).expect("read CMD_RELEASE_BUFFER");
        let kind = u32::from_le_bytes(msg[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(msg[4..8].try_into().unwrap());
        assert_eq!(kind, CMD_RELEASE_BUFFER);
        assert_eq!(size, 8);
        u64::from_le_bytes(msg[8..16].try_into().unwrap())
    }

    fn poll_for_frame(mirror: &mut Mirror, timeout: Duration) -> (slint::Image, u32, u32) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(frame) = mirror.poll() {
                return frame;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for Mirror::poll frame");
    }

    #[test]
    fn unixfdsink_ipc_memfd_nv12_decodes_two_frames_and_releases() {
        let dir = TempSocketDir::new();
        let sock_path = dir.socket_path();
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept mirror client");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set read timeout");

            let caps = b"video/x-raw, format=(string)NV12, width=(int)64, height=(int)48, colorimetry=(string)bt709\0";
            send_packet_with_fds(&mut stream, CMD_CAPS, caps, &[]);

            let (fd1, size1) = make_nv12_bars_memfd(
                64,
                48,
                [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)],
            );
            let p1 = build_new_buffer_payload(101, size1 as u64, 64, 48);
            send_packet_with_fds(&mut stream, CMD_NEW_BUFFER, &p1, &[fd1]);
            assert_eq!(read_release_id(&mut stream), 101);

            let (fd2, size2) = make_nv12_bars_memfd(
                64,
                48,
                [(0, 0, 255), (255, 255, 255), (255, 0, 0), (0, 255, 0)],
            );
            let p2 = build_new_buffer_payload(202, size2 as u64, 64, 48);
            send_packet_with_fds(&mut stream, CMD_NEW_BUFFER, &p2, &[fd2]);
            assert_eq!(read_release_id(&mut stream), 202);
        });

        let mut mirror = Mirror::new(sock_path);
        assert_eq!(mirror.poll(), None);
        assert!(mirror.connected());

        let (img1, w1, h1) = poll_for_frame(&mut mirror, Duration::from_secs(2));
        assert_eq!((w1, h1), (64, 48));
        let rgba1 = img1.to_rgba8().expect("frame 1 rgba8");
        let px1 = rgba1.as_slice();
        assert_eq!(px1.len(), 64 * 48);

        let non_black = px1
            .iter()
            .filter(|p| p.r > 16 || p.g > 16 || p.b > 16)
            .count();
        assert!(
            non_black as f32 / px1.len() as f32 >= 0.90,
            "expected non-black ratio >= 0.90, got {non_black}/{}",
            px1.len()
        );

        let bar0 = px1[24 * 64 + 8];
        let bar1 = px1[24 * 64 + 24];
        let bar2 = px1[24 * 64 + 40];
        let bar3 = px1[24 * 64 + 56];
        assert!(
            bar0.r > 220 && bar0.g < 30 && bar0.b < 30,
            "bar0 red expected, got {bar0:?}"
        );
        assert!(
            bar1.g > 220 && bar1.r < 30 && bar1.b < 30,
            "bar1 green expected, got {bar1:?}"
        );
        assert!(
            bar2.b > 220 && bar2.r < 30 && bar2.g < 30,
            "bar2 blue expected, got {bar2:?}"
        );
        assert!(
            bar3.r > 235 && bar3.g > 235 && bar3.b > 235,
            "bar3 white expected, got {bar3:?}"
        );

        let (r_min, r_max) = px1.iter().fold((255u8, 0u8), |(lo, hi), p| (lo.min(p.r), hi.max(p.r)));
        let (g_min, g_max) = px1.iter().fold((255u8, 0u8), |(lo, hi), p| (lo.min(p.g), hi.max(p.g)));
        let (b_min, b_max) = px1.iter().fold((255u8, 0u8), |(lo, hi), p| (lo.min(p.b), hi.max(p.b)));
        assert!(r_max - r_min > 200 && g_max - g_min > 200 && b_max - b_min > 200);

        let (img2, w2, h2) = poll_for_frame(&mut mirror, Duration::from_secs(2));
        assert_eq!((w2, h2), (64, 48));
        let rgba2 = img2.to_rgba8().expect("frame 2 rgba8");
        let px2 = rgba2.as_slice();
        let f2_bar0 = px2[24 * 64 + 8];
        assert!(
            f2_bar0.b > 220 && f2_bar0.r < 30 && f2_bar0.g < 30,
            "frame 2 bar0 blue expected, got {f2_bar0:?}"
        );
        assert_ne!(px1, px2);

        server.join().expect("server thread completed");
    }
}

#[test]
fn airplay_gst_plugin_feature_rank_prefers_h264_and_disables_other_v4l2_decoders() {
    let rank = quack::airplay::UXPLAY_GST_PLUGIN_FEATURE_RANK;
    for expected in [
        "v4l2h264dec:MAX",
        "v4l2vp9dec:NONE",
        "v4l2h265dec:NONE",
        "v4l2vp8dec:NONE",
    ] {
        assert!(
            rank.split(',').any(|item| item == expected),
            "missing {expected} in UXPLAY_GST_PLUGIN_FEATURE_RANK"
        );
    }
    assert!(
        !rank.split(',').any(|item| item == "v4l2h264dec:NONE"),
        "v4l2h264dec must not be disabled in UXPLAY_GST_PLUGIN_FEATURE_RANK"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn camera_pipeline_and_ffmpeg_hls_builders_match_expected_contracts() {
    use std::path::Path;

    use quack::cameras::{VideoBackend, ffmpeg_hls_args, pipeline_args_for_transport};
    use quack_agent::cameras::{CameraLayout, RtspTransport, StreamTransport};

    let hls_args = ffmpeg_hls_args(
        "http://127.0.0.1:8123/api/hls/test/index.m3u8",
        Some("Bearer demo"),
        false,
        CameraLayout::OneUp,
    )
    .expect("valid http HLS url");
    assert!(hls_args.windows(2).any(|w| w == ["-pix_fmt", "rgba"]));
    assert!(hls_args.iter().any(|a| a == "pipe:1"));
    assert!(hls_args.iter().any(|a| a.contains("scale=960:540")));
    assert!(hls_args.iter().any(|a| a == "Authorization: Bearer demo\r\n"));
    assert!(!hls_args.iter().any(|a| a == "pipe:3"));

    let hls_transport = StreamTransport::Hls {
        url: "http://127.0.0.1:8123/api/hls/test/index.m3u8"
            .parse()
            .unwrap(),
        expires_at: None,
        auth_header: None,
    };
    let gst_hls = pipeline_args_for_transport(
        &hls_transport,
        false,
        CameraLayout::TwoUp,
        VideoBackend::Software,
        Path::new(""),
    )
    .expect("HLS gst pipeline");
    assert!(gst_hls.iter().any(|a| a == "souphttpsrc"));
    assert!(gst_hls.iter().any(|a| a == "hlsdemux"));
    assert!(gst_hls.iter().any(|a| a == "force-sw-decoders=true"));

    let rtsp_transport = StreamTransport::Rtsp {
        url: "rtsp://camera.example/main".parse().unwrap(),
        protocol: RtspTransport::Tcp,
    };
    let gst_rtsp_dmabuf = pipeline_args_for_transport(
        &rtsp_transport,
        false,
        CameraLayout::OneUp,
        VideoBackend::DmaBuf,
        Path::new("/tmp/quack-cam-e2e.sock"),
    )
    .expect("RTSP dmabuf gst pipeline");
    assert!(gst_rtsp_dmabuf.iter().any(|a| a == "unixfdsink"));
    assert!(gst_rtsp_dmabuf.iter().any(|a| a == "v4l2h264dec"));
}
