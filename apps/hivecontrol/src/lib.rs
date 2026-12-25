//! Application services and runnable vertical-slice commands.

pub mod cli;

use std::sync::Arc;

use anyhow::{bail, Context};
use hive_protocol::input::{InputEvent, MouseButton};
use hive_protocol::video::DisplayMode;
use hive_sinks::{RecordingSink, SinkKind};
use hive_transport::client::AgentClient;
use hive_transport::server::{serve_agent, AgentConfig, AgentVideoSource};
use hive_video::EncodedVideoFrame;
use tokio::net::TcpListener;
use uuid::Uuid;

pub async fn run_self_test() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind loopback Agent")?;
    let address = listener.local_addr().context("read loopback address")?;
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let config = AgentConfig {
        agent_id: Uuid::new_v4(),
        password: "self-test".into(),
        sink: sink.clone(),
        display: primary_display(),
        video_source: Some(AgentVideoSource::new(video_tx.clone())),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });

    let mut client = AgentClient::connect(address, "self-test")
        .await
        .context("connect self-test Host")?;
    let events = vec![
        InputEvent::Key {
            scancode: 0x1e,
            down: true,
            repeat: false,
        },
        InputEvent::Key {
            scancode: 0x1e,
            down: false,
            repeat: false,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            at_current: false,
            x: 0x8000,
            y: 0x4000,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
            at_current: false,
            x: 0x8000,
            y: 0x4000,
        },
        InputEvent::Scroll { dx: 0, dy: 120 },
    ];
    for event in &events {
        client.send_input(event).await.context("send test input")?;
    }
    client.release_all().await.context("confirm release-all")?;

    let video_bytes: Vec<u8> = (0..5000).map(|value| (value % 251) as u8).collect();
    let mut received = None;
    for _ in 0..20 {
        video_tx
            .send(EncodedVideoFrame {
                id: 0,
                key: true,
                capture_us: 42,
                data: video_bytes.clone(),
            })
            .context("publish encoded test frame")?;
        if let Ok(Ok(frame)) =
            tokio::time::timeout(std::time::Duration::from_millis(50), client.recv_video()).await
        {
            received = Some(frame);
            break;
        }
    }
    let frame = received.context("receive fragmented video frame over UDP")?;
    if &*frame.data != video_bytes.as_slice() {
        bail!("Agent reassembled video bytes do not match the encoded frame");
    }
    let snapshot = sink.snapshot();
    if snapshot.applied != events {
        bail!("Agent applied events in an unexpected order");
    }
    if snapshot.release_calls != 1 {
        bail!(
            "release-all was confirmed {} times instead of once",
            snapshot.release_calls
        );
    }
    server.abort();
    Ok(())
}

fn primary_display() -> DisplayMode {
    DisplayMode {
        display_id: 0,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        primary: true,
    }
}
