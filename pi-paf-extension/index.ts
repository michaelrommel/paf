import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { hostname } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const execFileAsync = promisify(execFile);
const HERE = dirname(fileURLToPath(import.meta.url));

/**
 * Locate the schema.
 *
 * `@grpc/proto-loader` wants a file at runtime, and the extension always ships
 * inside the repository: a clone, a `pi install git:...` clone, or a local path
 * install all keep `proto/` one directory up. Reading it from there beats keeping a
 * synchronised second copy that can silently drift from the Rust crates.
 *
 * Node resolves module paths through symlinks by default, so this still finds the
 * repository when the extension is symlinked into `~/.pi/agent/extensions/`.
 *
 * The sibling candidate is a door left open for a detached copy, and the throw is
 * there because a missing schema is otherwise reported as a parse error.
 */
function resolveProtoPath(): string {
	const candidates = [join(HERE, "..", "proto", "paf.proto"), join(HERE, "paf.proto")];
	for (const candidate of candidates) {
		if (existsSync(candidate)) return candidate;
	}
	throw new Error(`paf: paf.proto not found, looked in ${candidates.join(", ")}`);
}

const PROTO_PATH = resolveProtoPath();
const DEFAULT_ADDR = "127.0.0.1:7878";
/** How long a single connectivity watch waits before it is re-armed. */
const WATCH_TIMEOUT_MS = 30_000;
/** Backstop re-announce interval, in case a state change is ever missed. */
const HEARTBEAT_MS = 60_000;
/** Give up on a report rather than holding up pi's shutdown. */
const CALL_DEADLINE_MS = 2_000;
/** Branches move under us, so the lookup is cached only briefly. */
const GIT_CACHE_MS = 5_000;
/** tmux sessions and windows get renamed, so the pane lookup expires too. */
const PANE_CACHE_MS = 5_000;

/**
 * Which machine this agent runs on.
 *
 * The daemon can be reached through an ssh reverse tunnel, so several tmux servers
 * may report into the same sidebar, and a tmux pane id is only unique per server.
 * The daemon treats its own hostname as the local one. PAF_HOST overrides, because
 * a hostname is not always the name you ssh to.
 */
const HOST = (process.env.PAF_HOST || hostname()).trim().split(".")[0];

/**
 * Public event contract of @juicesharp/rpiv-ask-user-question.
 *
 * `blocked` is emitted with `{ active: true }` while the questionnaire waits for
 * the user and cleared in a `finally`, so answer, cancel and error all release it.
 * `prompt` carries the questions; the `header` field is the short chip the tool
 * caps at 16 characters, which fits the sidebar detail line as is.
 *
 * The package documents these channels as immutable and append-only. If it is not
 * installed nothing ever emits them and the subscription is simply inert.
 */
const ASK_USER_BLOCKED_EVENT = "rpiv:ask-user:blocked";
const ASK_USER_PROMPT_EVENT = "rpiv:ask-user:prompt";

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
	host: string;
	/** tmux #{socket_path}: a pane id is only unique within one tmux server. */
	socket: string;
}

interface GitInfo {
	branch: string;
	worktree: boolean;
}

/**
 * Resolve the git branch of a directory, and whether it is a linked worktree.
 *
 * `--git-dir` and `--git-common-dir` are identical in a normal checkout. In a
 * linked worktree the former points inside `.git/worktrees/<name>` while the
 * latter still points at the shared `.git`, which is the cheapest reliable way
 * to tell the two apart.
 */
async function readGitInfo(cwd: string): Promise<GitInfo> {
	try {
		const { stdout } = await execFileAsync(
			"git",
			["-C", cwd, "rev-parse", "--git-dir", "--git-common-dir", "--abbrev-ref", "HEAD"],
			{ timeout: 2000 },
		);
		const lines = stdout.trimEnd().split("\n");
		if (lines.length < 3) return { branch: "", worktree: false };
		const [gitDir, commonDir, branch] = lines;
		return {
			// A detached HEAD reports literally "HEAD", which is not worth showing.
			branch: branch === "HEAD" ? "" : branch,
			worktree: resolve(cwd, gitDir) !== resolve(cwd, commonDir),
		};
	} catch {
		// Not a repo, or git missing.
		return { branch: "", worktree: false };
	}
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
	private cwd = "";
	private git: GitInfo = { branch: "", worktree: false };
	private gitCheckedAt = 0;
	private paneCheckedAt = 0;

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

	setCwd(cwd: string): void {
		if (cwd !== this.cwd) {
			this.cwd = cwd;
			this.gitCheckedAt = 0;
		}
	}

	/** Branch of the working directory, re-read at most every GIT_CACHE_MS. */
	private async gitInfo(): Promise<GitInfo> {
		if (!this.cwd) return { branch: "", worktree: false };
		const now = Date.now();
		if (now - this.gitCheckedAt < GIT_CACHE_MS) return this.git;
		this.gitCheckedAt = now;
		this.git = await readGitInfo(this.cwd);
		return this.git;
	}

	setDetail(detail: string): void {
		this.detail = detail;
	}

	/**
	 * Ask tmux for the full coordinates of the pane pi runs in.
	 *
	 * The pane id is stable for the life of the pane, but the session name, window
	 * index and window name all change when the user renames or moves things, so
	 * this is re-read periodically rather than cached once. Returns null outside tmux.
	 */
	async resolvePane(): Promise<PaneRef | null> {
		const pane = process.env.TMUX_PANE;
		if (!process.env.TMUX || !pane) return null;
		const now = Date.now();
		if (this.paneRef && now - this.paneCheckedAt < PANE_CACHE_MS) return this.paneRef;
		this.paneCheckedAt = now;
		try {
			const format =
				"#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}\t#{socket_path}";
			const { stdout } = await execFileAsync("tmux", ["display-message", "-p", "-t", pane, format]);
			const parts = stdout.replace(/\n$/, "").split("\t");
			if (parts.length === 5) {
				this.paneRef = {
					session: parts[0],
					window: Number.parseInt(parts[1], 10) || 0,
					windowName: parts[2],
					pane: parts[3],
					host: HOST,
					socket: parts[4],
				};
			}
		} catch {
			// tmux gone or busy. Keep whatever we resolved last.
		}
		return this.paneRef;
	}

	async report(state: AgentStateName, resync = false): Promise<void> {
		const paneRef = await this.resolvePane();
		if (!paneRef) return;
		if (!resync) this.lastState = state;
		const git = await this.gitInfo();
		// Awaited rather than fired and forgotten. The GONE report races the process
		// exit, and closing the channel underneath an in-flight call cancels it, which
		// used to leave dead agents in the sidebar forever.
		await new Promise<void>((resolve) => {
			this.client.reportAgentState(
				{
					paneRef,
					state,
					label: this.label,
					agentKind: "pi",
					timestampMs: Date.now().toString(),
					detail: this.detail,
					resync,
					branch: git.branch,
					worktree: git.worktree,
				},
				new grpc.Metadata(),
				{ deadline: Date.now() + CALL_DEADLINE_MS },
				() => {
					// Daemon absent or restarting. The connectivity watch re-announces.
					resolve();
				},
			);
		});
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
		r.setCwd(ctx.cwd);
		r.setLabel(basename(ctx.cwd));
		await r.report(AgentState.IDLE);
	});

	pi.on("session_info_changed", async (event, ctx: ExtensionContext) => {
		const r = get();
		r.setCwd(ctx.cwd);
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

	// Blocked on a human. The agent is not working and not finished, so neither
	// BUSY nor DONE describes it.
	let pendingHeader = "";

	pi.events.on(ASK_USER_PROMPT_EVENT, (payload: any) => {
		const first = payload?.questions?.[0];
		pendingHeader = typeof first?.header === "string" ? first.header : "";
	});

	pi.events.on(ASK_USER_BLOCKED_EVENT, (payload: any) => {
		const r = get();
		if (payload?.active) {
			r.setDetail(pendingHeader);
			void r.report(AgentState.NEEDS_ATTENTION);
		} else {
			// Answered, cancelled or failed. The turn continues, so back to BUSY;
			// if the agent is in fact done, agent_settled follows immediately.
			pendingHeader = "";
			r.setDetail("");
			void r.report(AgentState.BUSY);
		}
	});
}
