//! `GET …/sandboxes/{id}/exec/stream`: a command whose output comes as it is written.
//!
//! The caller sends the command as one text message (the body of `POST …/exec`). The output
//! comes in binary messages whose first byte is 1 for standard output and 2 for standard error,
//! and one text message ([`SandboxStreamEnd`]) ends it. Closing the socket kills the command.
//!
//! The rules are those of `exec`, with what an open terminal adds: a cross-origin page is
//! refused, and the command ends when the caller's access does.

use std::time::Duration;

use axum::extract::ws::{
	Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt as _, StreamExt as _};
use proto::sandbox::{
	SANDBOX_MAX_CMD, SANDBOX_STREAM_STDERR, SANDBOX_STREAM_STDOUT, SandboxExec, SandboxStreamEnd,
};
use tokio_tungstenite::tungstenite::Message as Agent;

use super::service::{self, Caller, Command, Opened};
use crate::auth::access::Need;
use crate::auth::permission::{Action, Resource};
use crate::auth::{AuthUser, SessionToken, access};
use crate::error::{AppResult, ServerError};
use crate::ids::{SandboxId, TeamId, UserId};
use crate::state::AppState;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// A caller that takes this long to read one message is gone.
const SEND_TIMEOUT: Duration = Duration::from_mins(1);

pub(super) async fn open(
	State(s): State<AppState>,
	headers: HeaderMap,
	user: AuthUser,
	token: AppResult<SessionToken>,
	Path((team, id)): Path<(TeamId, SandboxId)>,
	ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
	// A `GET` that runs a command: the origin guard of unsafe methods does not see it.
	if !crate::auth::origin::same_origin(&headers) {
		return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
	}
	let Ok(SessionToken(credential)) = token else {
		return ServerError::InvalidToken.into_response();
	};
	let ws = match ws {
		Ok(ws) => ws,
		Err(rejection) => return rejection.into_response(),
	};
	let caller = Caller {
		user: user.id,
		grant: user.grant,
	};
	let opened = match service::open_stream(&s, &caller, team, id).await {
		Ok(opened) => opened,
		Err(e) => return e.into_response(),
	};
	let who = (caller.user, team);
	ws.max_message_size(4 * SANDBOX_MAX_CMD)
		.on_upgrade(move |socket| run(s, opened, socket, credential, who))
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
	matches!(
		tokio::time::timeout(SEND_TIMEOUT, socket.send(message)).await,
		Ok(Ok(()))
	)
}

fn refused(why: &str) -> SandboxStreamEnd {
	SandboxStreamEnd {
		exit_code: -1,
		error: Some(why.to_owned()),
		..SandboxStreamEnd::default()
	}
}

async fn say(socket: &mut WebSocket, end: &SandboxStreamEnd) {
	if let Ok(text) = serde_json::to_string(end) {
		send(socket, Message::Text(text.into())).await;
	}
}

async fn command(
	socket: &mut WebSocket,
	s: &AppState,
	opened: &Opened,
) -> Result<SandboxExec, String> {
	let first = tokio::time::timeout(COMMAND_TIMEOUT, socket.recv()).await;
	let Ok(Some(Ok(Message::Text(text)))) = first else {
		return Err("send the command as the first message".to_owned());
	};
	let command: Command =
		serde_json::from_str(text.as_str()).map_err(|e| format!("the command: {e}"))?;
	opened.start(s, command).await.map_err(|e| e.to_string())
}

async fn run(
	s: AppState,
	mut opened: Opened,
	mut socket: WebSocket,
	credential: String,
	who: (UserId, TeamId),
) {
	let request = match command(&mut socket, &s, &opened).await {
		Ok(request) => request,
		Err(why) => return say(&mut socket, &refused(&why)).await,
	};
	let Ok(text) = serde_json::to_string(&request) else {
		return;
	};
	if opened
		.agent
		.socket
		.send(Agent::Text(text.into()))
		.await
		.is_err()
	{
		return say(&mut socket, &refused("the server's agent went away")).await;
	}
	// One for each stream: a value cannot span both.
	let mut masks = [opened.redactor.scrubber(), opened.redactor.scrubber()];
	let needs = [Need::Role(Action::Create, Resource::Sandbox)];
	let ended = access::ended(&s, &credential, who, &needs);
	tokio::pin!(ended);
	let end = loop {
		tokio::select! {
			message = opened.agent.socket.next() => match message {
				Some(Ok(Agent::Binary(bytes))) => {
					let Some((&stream, data)) = bytes.split_first() else { continue };
					let which = usize::from(stream == SANDBOX_STREAM_STDERR);
					let mut out = masks[which].push(data);
					if out.is_empty() {
						continue;
					}
					out.insert(0, stream);
					if !send(&mut socket, Message::Binary(out.into())).await {
						break None;
					}
				}
				Some(Ok(Agent::Text(text))) => {
					break Some(serde_json::from_str::<SandboxStreamEnd>(text.as_str())
						.unwrap_or_else(|_| refused("the server's agent answered nonsense")));
				}
				Some(Ok(Agent::Ping(_) | Agent::Pong(_) | Agent::Frame(_))) => {}
				Some(Ok(Agent::Close(_)) | Err(_)) | None => {
					break Some(refused("the server's agent went away"));
				}
			},
			message = socket.recv() => {
				if matches!(message, None | Some(Err(_) | Ok(Message::Close(_)))) {
					break None;
				}
			}
			() = &mut ended => break Some(refused("your access ended")),
		}
	};
	let exit_code = end
		.as_ref()
		.filter(|e| e.error.is_none())
		.map(|e| e.exit_code);
	if let Some(mut end) = end {
		for (stream, mask) in [SANDBOX_STREAM_STDOUT, SANDBOX_STREAM_STDERR]
			.into_iter()
			.zip(&mut masks)
		{
			let mut out = mask.finish();
			if !out.is_empty() {
				out.insert(0, stream);
				send(&mut socket, Message::Binary(out.into())).await;
			}
		}
		end.error = end.error.map(|e| opened.redactor.apply(&e).into_owned());
		say(&mut socket, &end).await;
	}
	opened.finish(&s, &request.cmd, exit_code).await;
}
