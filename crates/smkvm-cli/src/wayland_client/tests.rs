use super::*;
use std::os::unix::fs::PermissionsExt;

use reis::eis;
use reis::handshake::EisHandshaker;
use reis::request::{EisRequest, EisRequestConverter};
use smkvm_core::Client;
use smkvm_proto::ServerControl;

#[test]
fn token_rotation_replaces_even_a_world_readable_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    save_token(&path, "first").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    save_token(&path, "next").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "next");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn rejects_missing_or_invalid_regions() {
    assert!(monitors(&[]).is_err());
    let mut region = Region {
        x: 0,
        y: 0,
        width: 0,
        height: 1080,
        scale: 1.,
        mapping_id: None,
    };
    assert!(monitors(std::slice::from_ref(&region)).is_err());
    region.width = 1920;
    region.x = i32::MAX as u32;
    assert!(monitors(&[region]).is_err());
}

#[test]
fn retains_sub_notch_motion_on_both_axes() {
    let mut rest = Scroll::default();
    assert_eq!(discrete(&mut rest, Scroll::new(-80, 60)), Scroll::default());
    assert_eq!(
        discrete(&mut rest, Scroll::new(-50, 60)),
        Scroll::new(-120, -120)
    );
    assert_eq!(
        discrete(&mut rest, Scroll::new(130, -240)),
        Scroll::new(120, 240)
    );
    assert_eq!(rest, Scroll::default());
}

// Exercise actual EI messages without a desktop or a portal grant.
async fn compositor(ctx: &eis::Context) -> EisRequestConverter {
    let mut handshake = EisHandshaker::new(ctx, 1);
    let mut converter: Option<EisRequestConverter> = None;
    let pointer = Cap::PointerAbsolute | Cap::Button | Cap::Scroll;
    loop {
        ctx.read().unwrap();
        while let Some(request) = ctx.pending_request() {
            let PendingRequestResult::Request(request) = request else {
                panic!("invalid EI request")
            };
            if let Some(ref mut c) = converter {
                c.handle_request(request).unwrap();
                if let Some(EisRequest::Bind(bind)) = c.next_request() {
                    assert_eq!(bind.capabilities, pointer | Cap::Keyboard);
                    bind.seat
                        .add_device(None, eis::device::DeviceType::Virtual, pointer, |d| {
                            d.device().region(1920, 0, 800, 600, 2.);
                            d.device().region(0, 0, 1920, 1080, 1.);
                        })
                        .resumed();
                    bind.seat
                        .add_device(
                            None,
                            eis::device::DeviceType::Virtual,
                            Cap::Keyboard.into(),
                            |_| {},
                        )
                        .resumed();
                    ctx.flush().unwrap();
                    return converter.unwrap();
                }
            } else if let Some(response) = handshake.handle_request(request).unwrap() {
                assert_eq!(response.context_type, eis::handshake::ContextType::Sender);
                let c = EisRequestConverter::new(ctx, response, 1);
                // Mutter can ping between the handshake and the first seat.
                let _ = c.handle().connection().ping(1);
                let _ = c.handle().add_seat(None, pointer | Cap::Keyboard);
                ctx.flush().unwrap();
                converter = Some(c);
            }
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn framed_input_on_leave_disconnect_and_cancel() {
    let (a, b) = UnixStream::pair().unwrap();
    let ctx = eis::Context::new(a).unwrap();
    let (opened, mut server) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(open(b), compositor(&ctx))
    })
    .await
    .unwrap();
    let (devices, _events) = opened.unwrap();
    let monitors = devices.injector().monitors().unwrap();
    assert_eq!(monitors.len(), 2);
    assert!(monitors[0].primary);
    assert_eq!(monitors[0].id.as_str(), "eis-1");
    assert_eq!(monitors[1].local, Rect::new(1920, 0, 800, 600));
    assert_eq!(monitors[1].scale, 2.);

    for end in [
        Some(ServerControl::Leave),
        Some(ServerControl::Goodbye),
        None,
    ] {
        let mut client = Client::new(devices.injector());
        client.handle(ServerControl::Enter {
            at: Point::new(2000, 100),
            pressed: vec![Key(4), Key::RIGHT_CTRL],
            buttons: vec![MouseButton::Left],
        });
        client.handle(ServerControl::KeyEvent {
            key: Key(4),
            down: true,
            repeat: true,
        });
        client.handle(ServerControl::Wheel(Scroll::new(120, 240)));
        if let Some(msg) = end {
            client.handle(msg);
        }
        drop(client);
        ctx.read().unwrap();
        let mut observed = Vec::new();
        while let Some(PendingRequestResult::Request(request)) = ctx.pending_request() {
            server.handle_request(request).unwrap();
            while let Some(request) = server.next_request() {
                observed.push(match request {
                    EisRequest::PointerMotionAbsolute(p) => {
                        format!("at {} {}", p.dx_absolute, p.dy_absolute)
                    }
                    EisRequest::KeyboardKey(k) => format!("key {} {:?}", k.key, k.state),
                    EisRequest::Button(b) => format!("button {} {:?}", b.button, b.state),
                    EisRequest::ScrollDiscrete(s) => {
                        format!("scroll {} {}", s.discrete_dx, s.discrete_dy)
                    }
                    EisRequest::Frame(f) => {
                        assert!(f.time > 0);
                        continue;
                    }
                    EisRequest::DeviceStartEmulating(_) => continue,
                    other => panic!("unexpected request {other:?}"),
                });
            }
        }
        assert_eq!(
            observed,
            [
                "at 2000 100",
                "key 97 Press",
                "key 30 Press",
                "button 272 Press",
                "scroll 120 -240",
                "key 30 Released",
                "key 97 Released",
                "button 272 Released"
            ]
        );
    }
}

// A read can consume bytes without producing a complete event. The second
// write must wake the sender on its own, without a timer polling open().
#[tokio::test]
async fn a_split_handshake_wakes_the_sender_again() {
    use std::io::Read;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Get a real handshake_version message, then fragment it on the wire.
    let (source, mut wire) = UnixStream::pair().unwrap();
    let eis = eis::Context::new(source).unwrap();
    eis.handshake().handshake_version(1);
    eis.flush().unwrap();
    drop(eis);
    let mut message = Vec::new();
    wire.read_to_end(&mut message).unwrap();
    let (mut peer, client) = UnixStream::pair().unwrap();
    let queued = client.try_clone().unwrap();
    peer.write_all(&message[..8]).unwrap();
    peer.set_nonblocking(true).unwrap();
    let mut peer = tokio::net::UnixStream::from_std(peer).unwrap();

    let compositor = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while rustix::io::ioctl_fionread(&queued).unwrap() != 0 {
                tokio::task::yield_now().await;
            }
            peer.write_all(&message[8..]).await.unwrap();
            peer.read_u8().await.unwrap();
        })
        .await
        .expect("sender did not respond to the completed event");
        peer
    });
    tokio::select! {
        result = compositor => { let _peer = result.unwrap(); }
        _ = open(client) => panic!("unexpected end of EI setup"),
    }
}

#[tokio::test]
async fn monitoring_detects_a_disconnect_after_setup() {
    let (a, b) = UnixStream::pair().unwrap();
    let ctx = eis::Context::new(a).unwrap();
    let (opened, server) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(open(b), compositor(&ctx))
    })
    .await
    .unwrap();
    let (_devices, mut events) = opened.unwrap();
    server
        .handle()
        .disconnected(eis::connection::DisconnectReason::Disconnected, None);
    let error = tokio::time::timeout(Duration::from_secs(2), monitor(&mut events))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("disconnected"), "{error}");
}
