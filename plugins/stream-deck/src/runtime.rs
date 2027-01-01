use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corvid_ai_agents::intelligence::now_unix_ms;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message, WebSocket, connect};

use crate::controller::{ControllerEffects, StreamDeckController};
use crate::hub::HubClientHandle;
use crate::protocol::{InboundEvent, LaunchArgs, OutboundMessage};

const MAX_READ_TIMEOUT: Duration = Duration::from_millis(50);
const MIN_READ_TIMEOUT: Duration = Duration::from_millis(5);

pub fn run_plugin(args: LaunchArgs) -> Result<()> {
    let url = args.websocket_url();
    let (mut socket, _) =
        connect(&url).with_context(|| format!("connect Stream Deck WebSocket at {url}"))?;
    set_stream_timeout(socket.get_ref(), MAX_READ_TIMEOUT);

    send_message(
        &mut socket,
        &OutboundMessage::Register {
            event: args.register_event,
            uuid: args.plugin_uuid,
        },
    )?;

    let hub = HubClientHandle::spawn(args.runtime_dir);
    let mut controller = StreamDeckController::new();

    loop {
        let now = Instant::now();
        let timeout = next_read_timeout(controller.next_deadline(), now);
        set_stream_timeout(socket.get_ref(), timeout);

        match socket.read() {
            Ok(Message::Text(text)) => {
                let Ok(event) = InboundEvent::parse_json(text.as_str()) else {
                    continue;
                };
                let effects = controller.handle_inbound(event, Instant::now(), now_unix_ms());
                apply_effects(&mut socket, &hub, effects)?;
            }
            Ok(Message::Ping(payload)) => {
                let _ = socket.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(WsError::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => break,
            Err(err) => {
                eprintln!("corvid-stream-deck: WebSocket error: {err}");
                break;
            }
        }

        while let Some(update) = hub.try_recv_update() {
            let effects = controller.handle_hub_update(update, Instant::now(), now_unix_ms());
            apply_effects(&mut socket, &hub, effects)?;
        }

        let tick_effects = controller.handle_tick(Instant::now(), now_unix_ms());
        apply_effects(&mut socket, &hub, tick_effects)?;
    }

    hub.shutdown();
    Ok(())
}

fn next_read_timeout(deadline: Option<Instant>, now: Instant) -> Duration {
    let Some(deadline) = deadline else {
        return MAX_READ_TIMEOUT;
    };
    let remaining = deadline.saturating_duration_since(now);
    remaining.clamp(MIN_READ_TIMEOUT, MAX_READ_TIMEOUT)
}

fn set_stream_timeout(stream: &MaybeTlsStream<TcpStream>, timeout: Duration) {
    if let MaybeTlsStream::Plain(tcp) = stream {
        let _ = tcp.set_read_timeout(Some(timeout));
    }
}

fn send_message(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    message: &OutboundMessage,
) -> Result<()> {
    let text = serde_json::to_string(&message.to_json())?;
    socket.send(Message::Text(text.into()))?;
    Ok(())
}

fn apply_effects(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    hub: &HubClientHandle,
    effects: ControllerEffects,
) -> Result<()> {
    for (context, command) in effects.commands {
        hub.send_command(context, command);
    }
    for message in effects.messages {
        send_message(socket, &message)?;
    }
    Ok(())
}
