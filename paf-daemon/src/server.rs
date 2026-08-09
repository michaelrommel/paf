use paf_proto::v1::{
	Ack, AgentStateUpdate, Command, FocusEvent, SessionList, Snapshot, SnapshotRequest,
	SubscribeRequest,
	paf_server::{Paf, PafServer},
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::state::AppState;

pub struct PafService {
	state: AppState,
}

#[tonic::async_trait]
impl Paf for PafService {
	type SubscribeStream = ReceiverStream<Result<Command, Status>>;

	async fn report_agent_state(
		&self,
		request: Request<AgentStateUpdate>,
	) -> Result<Response<Ack>, Status> {
		let update = request.into_inner();
		tracing::debug!(?update, "agent state");
		self.state.apply_agent_update(update);
		Ok(Response::new(Ack {
			ok: true,
			message: String::new(),
		}))
	}

	async fn report_focus(&self, request: Request<FocusEvent>) -> Result<Response<Ack>, Status> {
		let event = request.into_inner();
		tracing::debug!(?event, "focus");
		self.state.apply_focus(event);
		Ok(Response::new(Ack {
			ok: true,
			message: String::new(),
		}))
	}

	async fn report_sessions(
		&self,
		request: Request<SessionList>,
	) -> Result<Response<Ack>, Status> {
		let list = request.into_inner();
		tracing::debug!(count = list.sessions.len(), "session list");
		self.state.apply_sessions(list);
		Ok(Response::new(Ack {
			ok: true,
			message: String::new(),
		}))
	}

	async fn subscribe(
		&self,
		request: Request<SubscribeRequest>,
	) -> Result<Response<Self::SubscribeStream>, Status> {
		let req = request.into_inner();
		let client_id = if req.client_id.is_empty() {
			format!("client-{}", crate::state::now_ms())
		} else {
			req.client_id
		};

		let (raw_tx, mut raw_rx) = mpsc::channel::<Command>(32);
		let (tx, rx) = mpsc::channel::<Result<Command, Status>>(32);

		// The returned id is the daemon's own, because two tmux plugins on two hosts
		// happily report the same client_id.
		let id = self
			.state
			.add_subscriber(client_id, req.host, req.socket, raw_tx);

		let state = self.state.clone();
		tokio::spawn(async move {
			while let Some(command) = raw_rx.recv().await {
				if tx.send(Ok(command)).await.is_err() {
					break;
				}
			}
			state.remove_subscriber(id);
		});

		Ok(Response::new(ReceiverStream::new(rx)))
	}

	async fn get_snapshot(
		&self,
		_request: Request<SnapshotRequest>,
	) -> Result<Response<Snapshot>, Status> {
		Ok(Response::new(self.state.snapshot()))
	}
}

/// Serve gRPC on an already bound listener, until the process ends.
///
/// Binding happens before this is called so that a second daemon fails loudly while
/// the terminal is still usable, rather than after the UI has taken it over.
pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> anyhow::Result<()> {
	let service = PafService { state };
	tonic::transport::Server::builder()
		.add_service(PafServer::new(service))
		.serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
		.await?;
	Ok(())
}
