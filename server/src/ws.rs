use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use tracing::{info, warn};

// TODO: once `engine::action::get_legal_moves` / `apply_action` are real,
// this should deserialize incoming text frames into `engine::Action`,
// apply them against a per-connection `engine::GameState`, and broadcast
// the resulting state (or an error) back out — instead of echoing.
pub async fn ws_handler(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(handle_socket)
}

async fn handle_socket(mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Text(text) => {
                info!(%text, "received ws message");
                if socket.send(Message::Text(text)).await.is_err() {
                    warn!("client disconnected mid-send");
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}
