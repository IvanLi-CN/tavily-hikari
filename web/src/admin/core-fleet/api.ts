import { requestJson } from "../../api/runtime";

/** One registered core version, as the inventory's parent row renders it. */
export interface CoreVersion {
	version: string;
	image: string;
	image_digest: string | null;
	protocol_min: number;
	protocol_max: number;
	config_schema_min: number;
	config_schema_max: number;
	features: string[];
	registered_at: number;
}

/** Spool counters a core reports in its heartbeat. */
export interface CoreSpool {
	instanceId: string;
	attached: boolean | null;
	bytes: number;
	unackedEvents: number;
	droppedTotal: number;
	oldestUnackedAt: number | null;
}

export interface CoreInstance {
	id: string;
	version: string;
	containerName: string;
	weight: number;
	state: string;
	desiredState: string;
	inflight: number;
	configRevision: number;
	configSource: string | null;
	deploymentId: string | null;
	lastHeartbeatAt: number | null;
	drainingStartedAt: number | null;
	spoolZeroAt: number | null;
	cleanupBlockedAt: number | null;
	lifecycleError: string | null;
	spoolUnacked: number;
	spool: CoreSpool;
}

export interface WeightSnapshot {
	at: number;
	stage: number;
	weights: Record<string, number>;
}

export interface CoreDeployment {
	id: string;
	fromVersion: string | null;
	toVersion: string;
	state: string;
	stage: number;
	targetWeights: Record<string, number>;
	nextWeights: Record<string, number> | null;
	weightHistory: WeightSnapshot[];
	stageNotBefore: number | null;
	error: string | null;
	reason: string | null;
	createdAt: number;
	updatedAt: number;
}

export interface CoreSnapshot {
	fleetAvailable: boolean;
	versions: CoreVersion[];
	instances: CoreInstance[];
	deployments: CoreDeployment[];
	openDeployment: CoreDeployment | null;
	deploymentPolicy: {
		stages: number[];
		minDwellSecs: number;
		warmupTimeoutSecs: number;
		drainTimeoutSecs: number;
	} | null;
	servingVersion: string | null;
	spool: CoreSpool[];
}

export interface TrafficPoint {
	at: number;
	requests: Record<string, number>;
}

export interface TrafficSeries {
	minutes: number;
	intervalSeconds: number;
	points: TrafficPoint[];
}

const invalid = (message: string) =>
	Object.assign(new Error(message), { code: "invalid_response" });

function hasShape<T extends object>(
	value: unknown,
	keys: (keyof T)[],
): value is T {
	if (!value || typeof value !== "object") return false;
	return keys.every((key) => key in (value as Record<string, unknown>));
}

export async function fetchCoreSnapshot(
	signal: AbortSignal,
): Promise<CoreSnapshot> {
	let body: CoreSnapshot;
	try {
		body = await requestJson<CoreSnapshot>("/api/admin/core", { signal });
	} catch (error) {
		// The console routes are mounted only on the control role, so every other role
		// answers 404. That means "this process runs no fleet", not "the read broke", and
		// the page must say so instead of showing a load failure.
		if (httpStatus(error) === 404) return unavailableSnapshot();
		throw error;
	}
	if (
		!hasShape<CoreSnapshot>(body, [
			"fleetAvailable",
			"versions",
			"instances",
			"deployments",
		])
	) {
		throw invalid("内核接口返回的数据格式无效。");
	}
	return body;
}

/** HTTP status carried by `requestJson` failures, read without asserting a shape. */
function httpStatus(error: unknown): number | undefined {
	if (typeof error !== "object" || error === null || !("status" in error)) {
		return undefined;
	}
	const status = error.status;
	return typeof status === "number" ? status : undefined;
}

/** The projection a process without a control plane would have served. */
function unavailableSnapshot(): CoreSnapshot {
	return {
		fleetAvailable: false,
		versions: [],
		instances: [],
		deployments: [],
		openDeployment: null,
		deploymentPolicy: null,
		servingVersion: null,
		spool: [],
	};
}

export async function fetchCoreTraffic(
	signal: AbortSignal,
): Promise<TrafficSeries> {
	const body = await requestJson<TrafficSeries>(
		"/api/admin/core/traffic?minutes=15&interval=5",
		{
			signal,
		},
	);
	if (!Array.isArray(body?.points) || typeof body.minutes !== "number") {
		throw invalid("流量接口返回的数据格式无效。");
	}
	return body;
}

function postJson<T>(path: string, body?: unknown): Promise<T> {
	return requestJson<T>(path, {
		method: "POST",
		headers: { "Content-Type": "application/json" },
		body: body === undefined ? undefined : JSON.stringify(body),
	});
}

export interface RegisterVersionInput {
	version: string;
	image: string;
	imageDigest?: string;
	protocolMin: number;
	protocolMax: number;
	configSchemaMin: number;
	configSchemaMax: number;
}

export interface DeployInput {
	toVersion: string;
	replicas: number;
}

/** Every mutating call returns a receipt line the page shows above the lists. */
export const coreApi = {
	async registerVersion(input: RegisterVersionInput): Promise<string> {
		// The admin API takes snake_case bodies (serde structs on the control plane), while
		// this module speaks camelCase. Translate at the boundary: posting the interface
		// directly makes serde drop every optional field and register protocol 0.
		const result = await postJson<{ version: string }>(
			"/api/admin/core/versions",
			{
				version: input.version,
				image: input.image,
				image_digest: input.imageDigest ?? null,
				protocol_min: input.protocolMin,
				protocol_max: input.protocolMax,
				config_schema_min: input.configSchemaMin,
				config_schema_max: input.configSchemaMax,
			},
		);
		if (!result?.version) throw invalid("未收到有效的登记回执。");
		return `已登记版本 ${result.version}`;
	},
	async pullVersion(version: string): Promise<string> {
		const result = await postJson<{
			version: string;
			imageDigest: string | null;
		}>(`/api/admin/core/versions/${encodeURIComponent(version)}/pull`);
		if (result?.version !== version)
			throw invalid("未收到有效的镜像拉取回执。");
		return `已拉取版本 ${result.version} 的镜像${result.imageDigest ? ` · ${result.imageDigest}` : ""}`;
	},
	async deploy(input: DeployInput): Promise<string> {
		const result = await postJson<CoreDeployment>("/api/admin/core/deploy", {
			to_version: input.toVersion,
			replicas: input.replicas,
		});
		if (!result?.id || !result.state) throw invalid("未收到有效的部署回执。");
		return `部署 ${result.id} · ${result.state}`;
	},
	async shift(deploymentId: string): Promise<string> {
		const result = await postJson<CoreDeployment>(
			`/api/admin/core/deployments/${encodeURIComponent(deploymentId)}/shift`,
		);
		if (result?.id !== deploymentId) throw invalid("未收到有效的切流回执。");
		return `部署 ${result.id} · ${result.state}`;
	},
	async rollback(deploymentId: string, reason?: string): Promise<string> {
		const result = await postJson<CoreDeployment>(
			`/api/admin/core/deployments/${encodeURIComponent(deploymentId)}/rollback`,
			reason ? { reason } : {},
		);
		if (result?.id !== deploymentId) throw invalid("未收到有效的回滚回执。");
		return `部署 ${result.id} · ${result.state}`;
	},
	async drain(
		instanceId: string,
		options?: { force?: boolean; reason?: string },
	): Promise<string> {
		const result = await postJson<{
			status?: string;
			instance?: CoreInstance;
			drainDelivered?: boolean;
		}>(
			`/api/admin/core/instances/${encodeURIComponent(instanceId)}/drain`,
			options ?? {},
		);
		if (result?.status === "accepted" || result?.instance) {
			// Weight is already zero either way, but a core that never acknowledged the drain
			// keeps serving in-flight work: reporting plain success would hide that.
			if (result.drainDelivered === false) {
				return `权重已归零，但核心未确认排水：${instanceId}`;
			}
			return options?.force
				? `已强制排水实例 ${instanceId}`
				: `已排水实例 ${instanceId}`;
		}
		throw invalid("未收到有效的排水回执。");
	},
	async prune(instanceIds: string[]): Promise<string> {
		const result = await postJson<{ pruned: string[]; retained: string[] }>(
			"/api/admin/core/instances/prune",
			{ instance_ids: instanceIds },
		);
		if (!Array.isArray(result?.pruned)) throw invalid("未收到有效的清理回执。");
		return result.pruned.length === instanceIds.length
			? `已清理 ${result.pruned.length} 个实例`
			: `已清理 ${result.pruned.length} 个实例，保留 ${result.retained.length} 个（服务端未满足清理条件，原因见实例行与审计记录）`;
	},
};

export const corePollingMs = 20_000;
export const coreTrafficPollingMs = 5_000;
