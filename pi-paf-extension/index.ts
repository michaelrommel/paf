import { execFile } from "node:child_process";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const execFileAsync = promisify(execFile);
const HERE = dirname(fileURLToPath(import.meta.url));
const PROTO_PATH = join(HERE, "paf.proto");
const DEFAULT_ADDR = "127.0.0.1:7878";
/** How long a single connectivity watch waits before it is re-armed. */
const WATCH_TIMEOUT_MS = 30_000;
/** Backstop re-announce interval, in case a state change is ever missed. */
const HEARTBEAT_MS = 60_000;

/** Mirrors paf.v1.AgentState. */
const AgentState = {
	IDLE: "AGENT_STATE_IDLE",
	BUSY: "AGENT_STATE_BUSY",
	DONE: "AGENT_STATE_DONE",
	NEEDS_ATTENTION: "AGENT_STATE_NEEDS_ATTENTION",
	GONE: "AGENT_STATE_GONE",
} as const;

type AgentStateName = (typeof AgentState)[keyof typeof AgentState];

interface PaneRef {
	session: string;
	window: number;
	windowName: string;
	pane: string;
}

/**
 * Thin wrapper around the generated gRPC client.
 *
 * Every call is fire and forget: the daemon is an optional companion process and
 * pi must never stall or fail because the sidebar is not running.
 */
class PafReporter {
	private client: any;
	private paneRef: PaneRef | null = null;
	private label = "";
	private detail = "";
	/** Last state actually reported, replayed after the daemon comes back. */
	private lastState: AgentStateName | null = null;
	private wasDisconnected = true;
	private closed = false;
	private heartbeat: NodeJS.Timeout | null = null;

	constructor(address: string) {
		const definition = protoLoader.loadSync(PROTO_PATH, {
			keepCase: false,
			longs: String,
			enums: String,
			defaults: true,
			oneofs: true,
		});
		const proto = grpc.loadPackageDefinition(definition) as any;
		this.client = new proto.paf.v1.Paf(address, grpc.credentials.createInsecure());
		this.watchConnectivity();

		// Safety net. The connectivity watch handles the normal daemon restart, but a
		// slow re-announce is still better than an agent that is invisible forever.
		this.heartbeat = setInterval(() => void this.resync(), HEARTBEAT_MS);
		this.heartbeat.unref();
	}

	/**
	 * Follow the channel through disconnect and reconnect.
	 *
	 * grpc-js reconnects on its own but the daemon keeps no state across restarts,
	 * so a reconnect has to be followed by re-announcing this agent. Passing `true`
	 * to getConnectivityState keeps the channel trying instead of parking in IDLE
	 * while no RPCs are in flight.
	 */
	private watchConnectivity(): void {
		if (this.closed) return;
		const channel: grpc.Channel = this.client.getChannel();
		const current = channel.getConnectivityState(true);

		if (current === grpc.connectivityState.READY) {
			if (this.wasDisconnected) {
				this.wasDisconnected = false;
				void this.resync();
			}
		} else {
			this.wasDisconnected = true;
		}

		channel.watchConnectivityState(current, Date.now() + WATCH_TIMEOUT_MS, () => {
			// Fires on any state change, and on the deadline. Either way, re-arm.
			this.watchConnectivity();
		});
	}

	/** Re-announce the last known state without retriggering the completion chime. */
	private async resync(): Promise<void> {
		if (this.closed || !this.lastState) return;
		await this.report(this.lastState, true);
	}

	setLabel(label: string): void {
		this.label = label;
	}

	setDetail(detail: string): void {
		this.detail = detail;
	}

	/**
	 * Ask tmux for the full coordinates of the pane pi runs in.
	 * Resolved once per session and cached; returns null outside tmux.
	 */
	async resolvePane(): Promise<PaneRef | null> {
		if (this.paneRef) return this.paneRef;
		const pane = process.env.TMUX_PANE;
		if (!process.env.TMUX || !pane) return null;
		try {
			const format = "#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}";
			const { stdout } = await execFileAsync("tmux", ["display-message", "-p", "-t", pane, format]);
			const parts = stdout.replace(/\n$/, "").split("\t");
			if (parts.length !== 4) return null;
			this.paneRef = {
				session: parts[0],
				window: Number.parseInt(parts[1], 10) || 0,
				windowName: parts[2],
				pane: parts[3],
			};
			return this.paneRef;
		} catch {
			return null;
		}
	}

	async report(state: AgentStateName, resync = false): Promise<void> {
		const paneRef = await this.resolvePane();
		if (!paneRef) return;
		if (!resync) this.lastState = state;
		this.client.reportAgentState(
			{
				paneRef,
				state,
				label: this.label,
				agentKind: "pi",
				timestampMs: Date.now().toString(),
				detail: this.detail,
				resync,
			},
			(_error: grpc.ServiceError | null) => {
				// Daemon absent or restarting. The connectivity watch re-announces.
			},
		);
	}

	close(): void {
		this.closed = true;
		if (this.heartbeat) {
			clearInterval(this.heartbeat);
			this.heartbeat = null;
		}
		try {
			this.client.close();
		} catch {
			// already gone
		}
	}
}

export default function (pi: ExtensionAPI) {
	const address = process.env.PAF_ADDR ?? DEFAULT_ADDR;
	let reporter: PafReporter | null = null;

	const get = (): PafReporter => {
		reporter ??= new PafReporter(address);
		return reporter;
	};

	pi.on("session_start", async (_event, ctx: ExtensionContext) => {
		const r = get();
		r.setLabel(basename(ctx.cwd));
		await r.report(AgentState.IDLE);
	});

	pi.on("session_info_changed", async (event, ctx: ExtensionContext) => {
		const r = get();
		r.setLabel(event.name ?? basename(ctx.cwd));
		await r.report(AgentState.IDLE);
	});

	pi.on("agent_start", async () => {
		const r = get();
		r.setDetail("");
		await r.report(AgentState.BUSY);
	});

	// Keeps the sidebar detail line in sync with what the agent is doing.
	pi.on("tool_execution_start", async (event: any) => {
		const r = get();
		r.setDetail(String(event?.toolName ?? ""));
		await r.report(AgentState.BUSY);
	});

	// agent_end may still be followed by retries, compaction or queued follow ups.
	// agent_settled is the point where pi will not continue on its own.
	pi.on("agent_settled", async () => {
		const r = get();
		r.setDetail("");
		await r.report(AgentState.DONE);
	});

	pi.on("session_shutdown", async () => {
		const r = get();
		await r.report(AgentState.GONE);
		r.close();
		reporter = null;
	});
}
