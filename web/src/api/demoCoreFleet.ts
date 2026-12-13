/**
 * Demo fixtures for the kernel console.
 *
 * Demo mode covers every admin page so the shell can be reviewed without a control plane
 * or Docker. The kernel page needs a small fleet that shows all the states it can render:
 * one version serving, one warming behind an open deployment, and one historical version.
 */

const now = () => Math.floor(Date.now() / 1000);

function instance(
	id: string,
	version: string,
	weight: number,
	state: string,
	extra: Record<string, unknown> = {},
) {
	return {
		id,
		version,
		containerName: `hikari-core-${id}`,
		weight,
		state,
		desiredState: "active",
		inflight: 0,
		configRevision: 42,
		configSource: "http://control:8787",
		deploymentId: null,
		lastHeartbeatAt: now() - 4,
		drainingStartedAt: null,
		spoolZeroAt: null,
		cleanupBlockedAt: null,
		lifecycleError: null,
		spoolUnacked: 0,
		spool: {
			instanceId: id,
			attached: true,
			bytes: 4096,
			unackedEvents: 0,
			droppedTotal: 0,
			oldestUnackedAt: null,
		},
		...extra,
	};
}

export interface DemoCoreSnapshot {
	[key: string]: unknown;
	openDeployment: Record<string, unknown>;
}

export function demoCoreSnapshot(): DemoCoreSnapshot {
	const created = now() - 600;
	return {
		fleetAvailable: true,
		versions: [
			{
				version: "1.4.0",
				image: "ghcr.io/ivanli-cn/tavily-hikari:1.4.0",
				image_digest:
					"sha256:8f3c1d9a5b7e4f2a6c8d0e1f3a5b7c9d1e3f5a7b9c1d3e5f7a9b1c3d5e7f9a1b",
				protocol_min: 1,
				protocol_max: 1,
				config_schema_min: 1,
				config_schema_max: 1,
				features: ["mcp", "http_tavily"],
				registered_at: created,
			},
			{
				version: "1.3.2",
				image: "ghcr.io/ivanli-cn/tavily-hikari:1.3.2",
				image_digest: null,
				protocol_min: 1,
				protocol_max: 1,
				config_schema_min: 1,
				config_schema_max: 1,
				features: ["mcp"],
				registered_at: created - 86_400,
			},
		],
		instances: [
			instance("a1", "1.3.2", 90, "running"),
			instance("b2", "1.4.0", 10, "running", { deploymentId: "dep-demo0001" }),
		],
		deployments: [
			{
				id: "dep-demo0001",
				fromVersion: "1.3.2",
				toVersion: "1.4.0",
				state: "shifting",
				stage: 1,
				autoAdvance: true,
				targetWeights: { a1: 90, b2: 10 },
				nextWeights: { a1: 50, b2: 50 },
				weightHistory: [
					{ at: created + 360, stage: 3, weights: { a1: 10, b2: 90 } },
					{ at: created + 240, stage: 2, weights: { a1: 50, b2: 50 } },
					{ at: created + 120, stage: 1, weights: { a1: 90, b2: 10 } },
					{ at: created, stage: 0, weights: { a1: 100, b2: 0 } },
				],
				stageNotBefore: now() + 20,
				error: null,
				reason: null,
				createdAt: created,
				updatedAt: now() - 30,
			},
		],
		openDeployment: {
			id: "dep-demo0001",
			fromVersion: "1.3.2",
			toVersion: "1.4.0",
			state: "shifting",
			stage: 1,
			autoAdvance: true,
			targetWeights: { a1: 90, b2: 10 },
			nextWeights: { a1: 50, b2: 50 },
			weightHistory: [
				{ at: created + 360, stage: 3, weights: { a1: 10, b2: 90 } },
				{ at: created + 240, stage: 2, weights: { a1: 50, b2: 50 } },
				{ at: created + 120, stage: 1, weights: { a1: 90, b2: 10 } },
				{ at: created, stage: 0, weights: { a1: 100, b2: 0 } },
			],
			stageNotBefore: now() + 20,
			error: null,
			reason: null,
			createdAt: created,
			updatedAt: now() - 30,
		},
		deploymentPolicy: {
			stages: [0, 10, 50, 100],
			minDwellSecs: 60,
			warmupTimeoutSecs: 1800,
			drainTimeoutSecs: 1800,
		},
		servingVersion: "1.3.2",
		spool: [
			{
				instanceId: "a1",
				attached: true,
				bytes: 4096,
				unackedEvents: 0,
				droppedTotal: 0,
				oldestUnackedAt: null,
			},
			{
				instanceId: "b2",
				attached: true,
				bytes: 2048,
				unackedEvents: 0,
				droppedTotal: 0,
				oldestUnackedAt: null,
			},
		],
	};
}

export function demoCoreTraffic(): unknown {
	const start = now() - 900;
	// A cutover steps through fixed weights and holds each one, so the timeline is a
	// staircase, not a ramp: 0 → 10 → 50 → 100, each resting several buckets.
	const stages = [0, 10, 50, 100];
	// 15 minutes at the advertised 5-second bucket: 180 points, 45 per stage.
	const intervalSeconds = 5;
	const total = 180;
	const bucketsPerStage = total / stages.length;
	const points = [];
	for (let index = 0; index < total; index += 1) {
		const at = start + index * intervalSeconds;
		const stageIndex = Math.min(
			stages.length - 1,
			Math.floor(index / bucketsPerStage),
		);
		const share = stages[stageIndex] / 100;
		points.push({
			at,
			requests: {
				"1.3.2": Math.round(180 * (1 - share)),
				"1.4.0": Math.round(180 * share),
			},
		});
	}
	return { minutes: 15, intervalSeconds, points };
}

function jsonResponse(payload: unknown, status = 200): Response {
	return new Response(JSON.stringify(payload), {
		status,
		headers: {
			"Content-Type": "application/json; charset=utf-8",
			"Cache-Control": "no-store",
		},
	});
}

/** Kernel console routes: the demo fleet and its traffic series. */
export function handleDemoCoreRoute(path: string): Response | null {
	if (path === "/api/admin/core") return jsonResponse(demoCoreSnapshot());
	if (path === "/api/admin/core/traffic")
		return jsonResponse(demoCoreTraffic());
	if (path === "/api/admin/core/deploy")
		return jsonResponse(demoCoreSnapshot().openDeployment, 202);
	if (path.endsWith("/shift") || path.endsWith("/rollback")) {
		return jsonResponse(demoCoreSnapshot().openDeployment, 202);
	}
	if (path.endsWith("/drain")) return jsonResponse({ status: "accepted" }, 202);
	if (path.endsWith("/prune")) {
		return jsonResponse(
			{ pruned: [], retained: [], stateDirsRetained: [] },
			202,
		);
	}
	if (path === "/api/admin/core/versions") {
		return jsonResponse(
			{ version: "1.5.0", image: "", imageDigest: null },
			201,
		);
	}
	if (path.endsWith("/pull")) {
		return jsonResponse({ version: "1.4.0", image: "", imageDigest: null });
	}
	if (path.startsWith("/api/admin/core/")) return jsonResponse({}, 202);
	return null;
}
