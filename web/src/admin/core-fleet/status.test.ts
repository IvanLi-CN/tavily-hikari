import { describe, expect, it } from "bun:test";

import type { CoreDeployment, CoreInstance } from "./api";
import {
	activeVersions,
	compareVersionsDesc,
	coreStatusForVersion,
	hasSpoolDrainProof,
	pruneBlock,
	weightShares,
} from "./status";

function instance(overrides: Partial<CoreInstance> = {}): CoreInstance {
	return {
		id: "inst-a",
		version: "1.0.0",
		containerName: "hikari-core-1",
		weight: 0,
		state: "running",
		desiredState: "active",
		inflight: 0,
		configRevision: 1,
		configSource: null,
		deploymentId: null,
		lastHeartbeatAt: 100,
		drainingStartedAt: null,
		spoolZeroAt: null,
		cleanupBlockedAt: null,
		spoolUnacked: 0,
		spool: {
			instanceId: "inst-a",
			attached: true,
			bytes: 0,
			unackedEvents: 0,
			droppedTotal: 0,
			oldestUnackedAt: null,
		},
		...overrides,
	};
}

function deployment(overrides: Partial<CoreDeployment> = {}): CoreDeployment {
	return {
		id: "dep-1",
		fromVersion: "0.9.0",
		toVersion: "1.0.0",
		state: "warming",
		stage: 0,
		targetWeights: {},
		nextWeights: null,
		weightHistory: [],
		stageNotBefore: null,
		error: null,
		reason: null,
		createdAt: 100,
		updatedAt: 100,
		...overrides,
	};
}

describe("coreStatusForVersion", () => {
	it("reports an in-flight rollout instead of the instance lifecycle it is orchestrating", () => {
		// The new version's instance is already running at weight 0. Without the deployment
		// priority, this would read as a plain instance state and lose "warming".
		const status = coreStatusForVersion({
			version: "1.0.0",
			instances: [instance({ state: "running" })],
			deployments: [deployment({ state: "warming" })],
		});
		expect(status).toBe("warming");
	});

	it("marks the source version as shifting while the target takes weight", () => {
		const deployments = [deployment({ state: "shifting", stage: 1 })];
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 10 })],
				deployments,
			}),
		).toBe("shifting");
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [instance({ id: "inst-b", version: "0.9.0", weight: 90 })],
				deployments,
			}),
		).toBe("shifting");
	});

	it("reports a failed target as failed while the old version keeps serving", () => {
		const deployments = [
			deployment({ state: "failed", error: "warm-up timeout" }),
		];
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				// `dead` is what the runtime reports for a container that died; `failed` is
				// control's deployment word and never appears in `state`.
				instances: [instance({ state: "dead" })],
				deployments,
			}),
		).toBe("failed");
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [instance({ id: "inst-b", version: "0.9.0", weight: 100 })],
				deployments,
			}),
		).toBe("serving");
	});

	it("reports a drained source as draining, never as serving", () => {
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [
					instance({
						version: "0.9.0",
						state: "running",
						desiredState: "draining",
					}),
				],
				deployments: [deployment({ state: "draining_old" })],
			}),
		).toBe("draining");
	});

	it("reports a dead source as failed instead of historical", () => {
		// The source is drained at the final stage, so a crash there lands while the
		// deployment still looks healthy. Reading it as history would hide an outage.
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [
					instance({
						version: "0.9.0",
						state: "dead",
						desiredState: "draining",
					}),
				],
				deployments: [deployment({ state: "draining_old" })],
			}),
		).toBe("failed");
	});
	it("reports a drained-then-stopped container as stopped, not draining", () => {
		// The console's drain leaves `desired_state = 'draining'`; the reconciler then stops
		// the container and never clears it. A stopped container is no longer draining, and
		// reporting it as such hides that the row is already prunable.
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [
					instance({
						version: "0.9.0",
						state: "stopped",
						desiredState: "draining",
					}),
				],
				deployments: [],
			}),
		).toBe("stopped");
		// The internal retire path is the other way a version comes to rest.
		expect(
			coreStatusForVersion({
				version: "0.9.0",
				instances: [
					instance({
						version: "0.9.0",
						state: "exited",
						desiredState: "retired",
					}),
				],
				deployments: [],
			}),
		).toBe("stopped");
	});

	it("reports a version whose active replicas all died as failed, not history", () => {
		// The reconciler records a vanished container as `stopped`; the routing intent is
		// what separates a crash from a deliberate stop.
		for (const state of ["stopped", "exited", "dead"]) {
			expect(
				coreStatusForVersion({
					version: "0.9.0",
					instances: [
						instance({ version: "0.9.0", state, desiredState: "active" }),
					],
					deployments: [],
				}),
			).toBe("failed");
		}
	});

	it("reports unused for a version with no instance and historical for an unknown lifecycle", () => {
		expect(
			coreStatusForVersion({
				version: "2.0.0",
				instances: [],
				deployments: [],
			}),
		).toBe("unused");
		// Pruning deletes the instance rows but keeps the deployment history, so a version
		// that served traffic is history rather than never-deployed.
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [],
				deployments: [
					deployment({
						state: "completed",
						fromVersion: "0.9.0",
						toVersion: "1.0.0",
					}),
				],
			}),
		).toBe("historical");
		// An unknown backend value must not surface as a raw English chip.
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ state: "some_new_state" })],
				deployments: [],
			}),
		).toBe("historical");
	});

	it("keeps serving when the pool holds weight, regardless of a finished deployment", () => {
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 100, state: "running" })],
				deployments: [deployment({ state: "completed" })],
			}),
		).toBe("serving");
	});
});

describe("spool drain proof", () => {
	it("requires a zero observed after the drain began", () => {
		expect(
			hasSpoolDrainProof(
				instance({ drainingStartedAt: 200, spoolZeroAt: 150 }),
			),
		).toBe(false);
		expect(
			hasSpoolDrainProof(
				instance({ drainingStartedAt: 200, spoolZeroAt: 200 }),
			),
		).toBe(true);
		expect(hasSpoolDrainProof(instance({ drainingStartedAt: 200 }))).toBe(
			false,
		);
	});

	it("treats a pre-window zero counter as the proof, like the control plane", () => {
		// Rows stopped before the drain window exist have no `drainingStartedAt`; the server
		// accepts their zero unacked counter, so the console must not block them forever.
		expect(hasSpoolDrainProof(instance({ spoolZeroAt: 300 }))).toBe(true);
		expect(hasSpoolDrainProof(instance({ spoolUnacked: 2 }))).toBe(false);
	});

	it("blocks prune on residual events, on a live instance and on a missing proof", () => {
		expect(
			pruneBlock(instance({ state: "stopped", spoolUnacked: 3 })),
		).toContain("未确认事件");
		expect(pruneBlock(instance({ state: "running", weight: 0 }))).toContain(
			"已停止",
		);
		expect(
			pruneBlock(
				instance({
					state: "stopped",
					weight: 0,
					desiredState: "draining",
					drainingStartedAt: 10,
				}),
			),
		).toContain("清零证明");
		expect(
			pruneBlock(
				instance({
					state: "stopped",
					weight: 0,
						desiredState: "draining",
					drainingStartedAt: 10,
					spoolZeroAt: 20,
				}),
			),
		).toBeUndefined();
	});

	it("blocks prune for a replica the server will never delete", () => {
		// The candidate test also demands a deliberate stop and a recorded heartbeat. An
		// `active` row that stopped is a crash, and a row that never heartbeated has no
		// acknowledgement to prove anything with: both would earn a `retained` receipt
		// that never changes.
		const proven = {
			state: "stopped",
			weight: 0,
			drainingStartedAt: 10,
			spoolZeroAt: 20,
		};
		expect(
			pruneBlock(instance({ ...proven, desiredState: "active" })),
		).toContain("已排水或已退役");
		expect(
			pruneBlock(
				instance({
					...proven,
					desiredState: "draining",
					lastHeartbeatAt: null,
				}),
			),
		).toContain("从未上报心跳");
		expect(
			pruneBlock(instance({ ...proven, desiredState: "retired" })),
		).toBeUndefined();
	});
});

describe("coreStatusForVersion transitions the table names", () => {
	it("reports the target as rolling back while the restore is in flight", () => {
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 0 })],
				deployments: [deployment({ state: "rolling_back" })],
			}),
		).toBe("rolling_back");
	});

	it("reports a rolled-back target as rolled back once it holds no weight", () => {
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 0 })],
				deployments: [deployment({ state: "rolled_back" })],
			}),
		).toBe("rolled_back");
	});

	it("reports a warmed target at weight zero as ready to shift", () => {
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 0 })],
				deployments: [deployment({ state: "ready" })],
			}),
		).toBe("ready");
	});

	it("prefers the open deployment over a newer terminal one", () => {
		// A finished cutover of another pair must not hide the rollout still running.
		const deployments = [
			deployment({ id: "dep-open", state: "shifting", createdAt: 100 }),
			deployment({
				id: "dep-done",
				state: "completed",
				createdAt: 200,
				fromVersion: "1.0.0",
				toVersion: "1.1.0",
			}),
		];
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 50 })],
				deployments,
			}),
		).toBe("shifting");
	});

	it("falls back to the newest terminal deployment when none is open", () => {
		const deployments = [
			deployment({ id: "dep-old", state: "rolled_back", createdAt: 100 }),
			deployment({ id: "dep-new", state: "failed", createdAt: 200 }),
		];
		expect(
			coreStatusForVersion({
				version: "1.0.0",
				instances: [instance({ weight: 0 })],
				deployments,
			}),
		).toBe("failed");
	});
});

describe("version ordering and weights", () => {
	it("orders versions numerically, not lexically", () => {
		const ordered = ["0.9.0", "0.10.0", "0.2.0"].sort(compareVersionsDesc);
		expect(ordered).toEqual(["0.10.0", "0.9.0", "0.2.0"]);
	});

	it("counts only positive weights as active and normalises shares", () => {
		const instances = [
			instance({ id: "a", version: "1.0.0", weight: 30 }),
			instance({ id: "b", version: "0.9.0", weight: 70 }),
			instance({ id: "c", version: "0.8.0", weight: 0 }),
		];
		expect(activeVersions(instances)).toEqual(["1.0.0", "0.9.0"]);
		const shares = weightShares(instances);
		expect(shares.get("1.0.0")).toBeCloseTo(0.3);
		expect(shares.get("0.9.0")).toBeCloseTo(0.7);
		expect(shares.get("0.8.0")).toBeUndefined();
	});

	it("returns no share for an empty or all-zero pool", () => {
		expect(weightShares([]).size).toBe(0);
		expect(weightShares([instance({ weight: 0 })]).size).toBe(0);
	});

	it("sums a version's replicas into its pool share", () => {
		// The engine spreads a version's stage share across that version's replicas, so a
		// version's pool share is the sum of its replicas, not the largest one.
		const shares = weightShares([
			instance({ id: "a", version: "1.0.0", weight: 25 }),
			instance({ id: "b", version: "1.0.0", weight: 25 }),
			instance({ id: "c", version: "0.9.0", weight: 50 }),
		]);
		expect(shares.get("1.0.0")).toBeCloseTo(0.5);
		expect(shares.get("0.9.0")).toBeCloseTo(0.5);
	});
});
