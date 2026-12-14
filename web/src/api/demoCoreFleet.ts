/**
 * Demo fixtures for the kernel console.
 *
 * Demo mode covers every admin page so the shell can be reviewed without a control plane
 * or Docker. The fleet is one cutover at stage 2 (50/50) between two versions, which is
 * what the page renders: a source version, a target version with an open deployment, and
 * the weight staircase that deployment's history describes.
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

/**
 * The instances as the demo currently claims them.
 *
 * Drain and prune change this list, so a receipt never contradicts the snapshot the page
 * reloads right after it. Placement, stage weights and rollback stay fixture values: the
 * demo answers those from a fixed cutover instead of re-implementing the state machine.
 */
let demoInstances: Record<string, unknown>[] | null = null;

function instances(): Record<string, unknown>[] {
	demoInstances ??= [
		instance("a1", "1.3.2", 50, "running"),
		instance("b2", "1.4.0", 50, "running", { deploymentId: "dep-demo0001" }),
		// A retired instance the prune refused: the row keeps the reason the server
		// recorded, and the missing heartbeat keeps the action blocked as it would be
		// against a real control plane.
		instance("c3", "1.3.2", 0, "stopped", {
			desiredState: "retired",
			drainingStartedAt: now() - 1800,
			lastHeartbeatAt: null,
			cleanupBlockedAt: now() - 900,
			spool: {
				instanceId: "c3",
				attached: false,
				bytes: 0,
				unackedEvents: 0,
				droppedTotal: 0,
				oldestUnackedAt: null,
			},
		}),
	];
	return demoInstances;
}

export function demoCoreSnapshot(): DemoCoreSnapshot {
	const created = now() - 600;
	// One literal, referenced twice: the open deployment and the record list must never
	// describe two different cutovers.
	const deployment = {
		id: "dep-demo0001",
		fromVersion: "1.3.2",
		toVersion: "1.4.0",
		state: "shifting",
		stage: 2,
		targetWeights: { a1: 50, b2: 50 },
		nextWeights: { a1: 0, b2: 100 },
		weightHistory: [
			{ at: created, stage: 0, weights: { a1: 100, b2: 0 } },
			{ at: created + 300, stage: 1, weights: { a1: 90, b2: 10 } },
			{ at: now() - 30, stage: 2, weights: { a1: 50, b2: 50 } },
		],
		stageNotBefore: now() + 30,
		error: null,
		reason: null,
		createdAt: created,
		updatedAt: now() - 30,
	};
	return {
		fleetAvailable: true,
		versions: [
			{
				version: "1.4.0",
				image: "ghcr.io/ivanli-cn/tavily-hikari:1.4.0",
				imageDigest:
					"sha256:8f3c1d9a5b7e4f2a6c8d0e1f3a5b7c9d1e3f5a7b9c1d3e5f7a9b1c3d5e7f9a1b",
				protocolMin: 1,
				protocolMax: 1,
				configSchemaMin: 1,
				configSchemaMax: 1,
				features: ["mcp", "http_tavily"],
				build: null,
				registeredAt: created,
			},
			{
				version: "1.3.2",
				image: "ghcr.io/ivanli-cn/tavily-hikari:1.3.2",
				imageDigest: null,
				protocolMin: 1,
				protocolMax: 1,
				configSchemaMin: 1,
				configSchemaMax: 1,
				features: ["mcp"],
				build: null,
				registeredAt: created - 86_400,
			},
		],
		instances: instances().map((row) => ({ ...row })),
		deployments: [deployment],
		openDeployment: deployment,
		deploymentPolicy: {
			stages: [0, 10, 50, 100],
			minDwellSecs: 60,
			warmupTimeoutSecs: 1800,
			drainTimeoutSecs: 1800,
			maxReplicas: 8,
		},
		servingVersion: "1.3.2",
		// The spool rows follow the instance list, so a pruned instance cannot leave a
		// spool record pointing at nothing.
		spool: instances().map((row) => row.spool),
	};
}

/** Applies the two mutations the fixture can represent without a second state machine. */
function drainDemoInstance(instanceId: string) {
	const row = instances().find((candidate) => candidate.id === instanceId);
	if (!row) return;
	row.weight = 0;
	row.desiredState = "draining";
	// The drain window opens here. Without it the console would read the pre-drain
	// counter as proof and show a cleared spool for a drain nothing observed.
	row.drainingStartedAt = now();
	row.spoolZeroAt = null;
}

function pruneDemoInstances(instanceIds: string[]) {
	if (!demoInstances) return;
	demoInstances = demoInstances.filter(
		(candidate) => !instanceIds.includes(String(candidate.id)),
	);
}

export function demoCoreTraffic(): unknown {
	const start = now() - 900;
	// A cutover steps through fixed weights and holds each one, so the timeline is a
	// staircase, not a ramp: 0 → 10 → 50 → 100, each resting several buckets.
	// 15 minutes at the advertised 5-second bucket. The cutover is at stage 2, so the
	// series ends at 50/50 rather than showing a completed rollout the fleet has not
	// reached.
	const intervalSeconds = 5;
	const total = 180;
	const points = [];
	const stageOneAt = now() - 300;
	const stageTwoAt = now() - 30;
	for (let index = 0; index < total; index += 1) {
		const at = start + index * intervalSeconds;
		// Mirrors the deployment's own weight history: 100/0, then 90/10, then 50/50.
		const share = at < stageOneAt ? 0 : at < stageTwoAt ? 0.1 : 0.5;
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

/** The version the caller asked to register, so the receipt matches the request. */
function postedVersion(init?: RequestInit): string | null {
	if (typeof init?.body !== "string") return null;
	try {
		const parsed: unknown = JSON.parse(init.body);
		if (
			typeof parsed !== "object" ||
			parsed === null ||
			!("version" in parsed)
		) {
			return null;
		}
		const version = parsed.version;
		return typeof version === "string" ? version : null;
	} catch {
		return null;
	}
}

function postedInstanceIds(init?: RequestInit): string[] {
	if (typeof init?.body !== "string") return [];
	try {
		const parsed: unknown = JSON.parse(init.body);
		if (typeof parsed !== "object" || parsed === null) return [];
		const ids = (parsed as { instance_ids?: unknown }).instance_ids;
		return Array.isArray(ids)
			? ids.filter((id): id is string => typeof id === "string")
			: [];
	} catch {
		return [];
	}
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
export function handleDemoCoreRoute(
	path: string,
	method: string,
	init?: RequestInit,
): Response | null {
	// The core namespace is the only surface this handler owns; answering a suffix like
	// `/shift` for an unrelated demo route would shadow its real response.
	if (path !== "/api/admin/core" && !path.startsWith("/api/admin/core/")) {
		return null;
	}
	if (path === "/api/admin/core") return jsonResponse(demoCoreSnapshot());
	if (path === "/api/admin/core/traffic")
		return jsonResponse(demoCoreTraffic());
	// Everything below mutates the fixture, so it answers only the writes the console
	// sends: a GET on one of these paths is a routing mistake, not an action.
	if (method !== "POST") return null;
	if (path === "/api/admin/core/deploy")
		return jsonResponse(demoCoreSnapshot().openDeployment, 202);
	if (path.endsWith("/shift") || path.endsWith("/rollback")) {
		return jsonResponse(demoCoreSnapshot().openDeployment, 202);
	}
	if (path.endsWith("/drain")) {
		const instanceId = path.match(/\/instances\/([^/]+)\/drain$/)?.[1];
		if (instanceId) drainDemoInstance(decodeURIComponent(instanceId));
		return jsonResponse({ status: "accepted" }, 202);
	}
	if (path.endsWith("/prune")) {
		// Echo the ids the caller named: a receipt in which the requested instance appears
		// in neither `pruned` nor `retained` is something no real backend can answer.
		const requested = postedInstanceIds(init);
		pruneDemoInstances(requested);
		return jsonResponse({ pruned: requested, retained: [] }, 202);
	}
	if (path === "/api/admin/core/versions") {
		return jsonResponse(
			{ version: postedVersion(init) ?? "1.5.0", image: "", imageDigest: null },
			201,
		);
	}
	const pull = path.match(/^\/api\/admin\/core\/versions\/([^/]+)\/pull$/);
	if (pull) {
		return jsonResponse({
			version: decodeURIComponent(pull[1]),
			image: "",
			imageDigest: null,
		});
	}
	if (path.startsWith("/api/admin/core/")) return jsonResponse({}, 202);
	return null;
}
