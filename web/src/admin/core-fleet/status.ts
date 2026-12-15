import type { CoreDeployment, CoreInstance, CoreVersion } from "./api";

/**
 * The one status a version may show.
 *
 * Two state machines describe a version at once: the deployment orchestrating it and the
 * lifecycle of its instances. Rendering both produced rows with two chips that disagreed.
 * These states are derived, never stored: the backend has no such field, and adding one
 * would give the two machines a third opinion to keep in sync.
 */
export type CoreStatus =
	| "failed"
	| "rolling_back"
	| "rolled_back"
	| "draining"
	| "warming"
	| "ready"
	| "shifting"
	| "serving"
	| "stopped"
	| "unused"
	| "historical";

export type CoreStatusTone =
	"success" | "warning" | "error" | "neutral" | "info";

export const coreStatusLabels: Record<CoreStatus, string> = {
	failed: "失败",
	rolling_back: "回滚中",
	rolled_back: "已回滚",
	draining: "排水中",
	warming: "预热中",
	ready: "待切换",
	shifting: "切换中",
	serving: "接流中",
	stopped: "已停止",
	unused: "未部署",
	historical: "历史",
};

/** Tone per status. A new status must be given one here, or it will not compile. */
const tones: Record<CoreStatus, CoreStatusTone> = {
	failed: "error",
	rolling_back: "warning",
	rolled_back: "warning",
	draining: "warning",
	warming: "warning",
	serving: "success",
	ready: "info",
	shifting: "info",
	stopped: "neutral",
	unused: "neutral",
	historical: "neutral",
};

export function coreStatusTone(status: CoreStatus): CoreStatusTone {
	return tones[status];
}

const terminalDeploymentStates: Record<string, true> = {
	completed: true,
	failed: true,
	rolled_back: true,
};
/**
 * Container states control writes into `state`.
 *
 * The field holds whatever the runtime reports, plus `stopped` when control stopped the
 * container itself. The console's own vocabulary (`draining`, `retired`) lives in
 * `desiredState`, and `pruned` never exists at all because prune deletes the row.
 */
const stoppedContainerStates: Record<string, true> = {
	stopped: true,
	exited: true,
	created: true,
};
/** Container states the engine reports for a process that is no longer up. */
const notRunningContainerStates: Record<string, true> = {
	created: true,
	dead: true,
	stopped: true,
	exited: true,
};

/**
 * Whether an instance died while it was supposed to be serving.
 *
 * The reconciler records a vanished container as `stopped`, which is the same word a
 * deliberate stop produces. The routing intent is what separates them: an instance that
 * is still `active` but no longer running crashed, and a version whose replicas all did
 * that must be reported as failed rather than as history.
 */
export function isCrashed(instance: CoreInstance): boolean {
	// A retired instance is meant to be down: reporting it as a crash would keep the
	// version red forever after a normal retire.
	if (instance.state === "dead" && instance.desiredState !== "retired") return true;
	return (
		instance.desiredState === "active" &&
		notRunningContainerStates[instance.state] === true
	);
}

export function isTerminalDeployment(state: string): boolean {
	return terminalDeploymentStates[state] === true;
}

/** An instance may be drained only while it is still in rotation. */
export function isDrainable(instance: CoreInstance): boolean {
	return instance.desiredState === "active" && instance.state === "running";
}

interface VersionInputs {
	version: CoreVersion | string;
	instances: CoreInstance[];
	deployments: CoreDeployment[];
}

function versionName(version: CoreVersion | string): string {
	return typeof version === "string" ? version : version.version;
}

/**
 * Derives the single visible status for one version.
 *
 * Order matters: the table is a priority list, so an in-flight deployment wins over the
 * lifecycle of instances it is still orchestrating.
 */
export function coreStatusForVersion({
	version,
	instances,
	deployments,
}: VersionInputs): CoreStatus {
	const name = versionName(version);
	const mine = instances.filter((instance) => instance.version === name);
	const active = mine.some((instance) => instance.weight > 0);

	// Only deployments that name this version, newest first.
	const relevant = deployments
		.filter(
			(deployment) =>
				deployment.toVersion === name || deployment.fromVersion === name,
		)
		.sort((left, right) => right.createdAt - left.createdAt);
	const open = relevant.find(
		(deployment) => !isTerminalDeployment(deployment.state),
	);
	const latest = open ?? relevant[0];
	const role = latest
		? latest.toVersion === name
			? "target"
			: latest.fromVersion === name
				? "source"
				: "none"
		: "none";

	if (latest?.state === "failed" && role === "target") return "failed";
	// A dead container is a failure whoever owns it: a source that died mid-drain must not
	// be reported as history, or an operator reads a real outage as a finished rollout.
	if (mine.length > 0 && mine.every(isCrashed)) {
		return "failed";
	}
	if (latest?.state === "rolling_back") return "rolling_back";
	if (latest?.state === "rolled_back" && role === "target" && !active)
		return "rolled_back";
	if (latest?.state === "draining_old" && role === "source") return "draining";
	if (
		latest &&
		(latest.state === "pending" || latest.state === "warming") &&
		role === "target"
	) {
		return "warming";
	}
	if (latest?.state === "ready" && role === "target" && !active) return "ready";
	if (latest?.state === "shifting" && (role === "target" || role === "source"))
		return "shifting";

	if (active) return "serving";
	// Drain and warm-up are still in flight, so they outrank the stop/prune phases that a
	// sibling replica may already have entered. The composite table orders them that way.
	//
	// The container must still be up: the reconciler stops a drained replica and leaves
	// `desired_state` alone, so without this guard every console-drained instance would keep
	// reporting 排水中 after it finished, and the 已停止 row below could never be reached.
	if (
		mine.some(
			(instance) =>
				instance.desiredState === "draining" && instance.state === "running",
		)
	)
		return "draining";
	// A pruned version keeps its deployment rows, so it is history rather than never-deployed.
	if (mine.length === 0) return relevant.length === 0 ? "unused" : "historical";
	if (mine.every((instance) => stoppedContainerStates[instance.state] === true))
		return "stopped";
	return "historical";
}

/**
 * Whether an instance carries a post-drain spool proof.
 *
 * A single zero reading is not a proof: the instance may have been empty all along, or it
 * may have accepted new events after. The proof is a zero observed after the drain began.
 *
 * Rows that predate the drain window carry no `drainingStartedAt`; the control plane treats
 * their zero unacked counter as the proof, and the console must agree or those rows could
 * never be pruned.
 */
export function hasSpoolDrainProof(instance: CoreInstance): boolean {
	if (instance.drainingStartedAt == null) return instance.spoolUnacked === 0;
	// The control plane requires both: a zero observed inside the window *and* an empty
	// unacked counter. Comparing timestamps alone would label a still-draining instance
	// as proven and show the operator a proof prune will refuse.
	if (instance.spoolZeroAt == null || instance.spoolUnacked > 0) return false;
	return instance.spoolZeroAt >= instance.drainingStartedAt;
}

/** Why prune is blocked for this instance, or `undefined` when it may run. */
export function pruneBlock(instance: CoreInstance): string | undefined {
	if (instance.spoolUnacked > 0) {
		return `Spool 仍有 ${instance.spoolUnacked} 条未确认事件。`;
	}
	if (instance.state !== "stopped" || instance.weight !== 0) {
		return "仅可清理已停止且权重为 0 的实例。";
	}
	// The server's candidate test also requires an idle row; a stopped instance never
	// heartbeats again, so a stale in-flight count would make the prune a silent no-op.
	if (instance.inflight > 0) {
		return `实例仍有 ${instance.inflight} 个在途请求。`;
	}
	// The server's recorded-acknowledgement path (`final_heartbeat_ack_proves_drained`)
	// only accepts a row it deliberately took out of rotation: a replica that crashed
	// (`active`, stored as `stopped`) is never prunable however clean its counters look,
	// and offering the action would only earn a `retained` receipt.
	if (instance.desiredState !== "draining" && instance.desiredState !== "retired") {
		return "仅可清理已排水或已退役的实例。";
	}
	// The proof is the instance's own final acknowledgement, so the row needs at least one
	// heartbeat: nothing recorded means nothing acknowledged.
	if (instance.lastHeartbeatAt == null) {
		return "实例从未上报心跳，无法确认 spool 已排空。";
	}
	if (!hasSpoolDrainProof(instance)) {
		return "尚未取得排水后的 spool 清零证明。";
	}
	return undefined;
}

const versionPart = (value: string) => {
	const numeric = Number(value);
	return Number.isFinite(numeric) ? numeric : value;
};

/** Descending order for the `X.Y.Z` versions the control plane registers. */
export function compareVersionsDesc(left: string, right: string): number {
	const a = left.split(/[.-]/).map(versionPart);
	const b = right.split(/[.-]/).map(versionPart);
	const length = Math.max(a.length, b.length);
	for (let index = 0; index < length; index += 1) {
		const l = a[index];
		const r = b[index];
		if (l === r) continue;
		if (l === undefined) return 1;
		if (r === undefined) return -1;
		if (typeof l === "number" && typeof r === "number") return r - l;
		return String(r).localeCompare(String(l));
	}
	return 0;
}

/** Versions actually serving traffic: positive weight only. */
export function activeVersions(instances: CoreInstance[]): string[] {
	const weights = new Map<string, number>();
	for (const instance of instances) {
		if (instance.weight > 0) {
			weights.set(
				instance.version,
				(weights.get(instance.version) ?? 0) + instance.weight,
			);
		}
	}
	return [...weights.keys()].sort(compareVersionsDesc);
}

/** Normalised share of the pool each version holds. */
export function weightShares(instances: CoreInstance[]): Map<string, number> {
	const total = instances.reduce((sum, instance) => sum + instance.weight, 0);
	const shares = new Map<string, number>();
	if (total === 0) return shares;
	for (const instance of instances) {
		// A zero-weight version holds no share of the pool; omitting it keeps the caller from
		// rendering a version that is not taking traffic as if it were.
		if (instance.weight <= 0) continue;
		shares.set(
			instance.version,
			(shares.get(instance.version) ?? 0) + instance.weight / total,
		);
	}
	return shares;
}
