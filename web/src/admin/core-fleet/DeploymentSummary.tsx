import { useCallback, useMemo, useState } from "react";

import { StatusBadge } from "../../components/StatusBadge";
import { Button } from "../../components/ui/button";
import SegmentedTabs from "../../components/ui/SegmentedTabs";
import { systemSettingsCoreDeploymentsPath } from "../routes";
import type { CoreDeployment, CoreInstance, TrafficSeries } from "./api";
import DeploymentTimeline, {
	type TimelineRow,
	trackColor,
} from "./DeploymentTimeline";
import {
	coreStatusForVersion,
	coreStatusLabels,
	coreStatusTone,
	isTerminalDeployment,
} from "./status";

type Metric = "actual" | "configured";

/** `MM-DD HH:mm:ss`, matching the bucket granularity the timeline draws. */
function shortTime(epoch: number): string {
	return new Date(epoch * 1000).toLocaleString("zh-CN", {
		month: "2-digit",
		day: "2-digit",
		hour: "2-digit",
		minute: "2-digit",
		second: "2-digit",
		hour12: false,
	});
}

function displayNumber(value: number): string {
	return value.toLocaleString("zh-CN", { maximumFractionDigits: 2 });
}

/** Percent shares of a weight map; zero weights are skipped, not rendered as `0%`. */
function normalizedShares(
	weights: Record<string, number>,
): Map<string, number> {
	const entries = Object.entries(weights).filter(([, value]) => value > 0);
	const total = entries.reduce((sum, [, value]) => sum + value, 0);
	const shares = new Map<string, number>();
	if (total <= 0) return shares;
	for (const [version, value] of entries) {
		shares.set(version, (value / total) * 100);
	}
	return shares;
}

interface DeploymentSummaryProps {
	onNavigate: (path: string) => void;
	instances: CoreInstance[];
	deployments: CoreDeployment[];
	traffic: TrafficSeries | undefined;
	trafficLoaded: boolean;
	trafficFailed: boolean;
}

/**
 * Weight (or completed-request) timeline for the versions in play.
 *
 * Both readings matter and they answer different questions: configured weight says what
 * the router was told, completed requests say what the pool actually served. A cutover
 * looks instantaneous in the first and shows its tail in the second.
 */
export default function DeploymentSummary({
	instances,
	deployments,
	traffic,
	trafficLoaded,
	trafficFailed,
	onNavigate,
}: DeploymentSummaryProps): JSX.Element {
	const [metric, setMetric] = useState<Metric>("actual");
	const interval = traffic?.intervalSeconds ?? 5;

	const actualPoints = useMemo(
		() =>
			(traffic?.points ?? []).map((point) => ({
				at: point.at,
				requests: point.requests,
			})),
		[traffic],
	);
	// The series carries a bucket for every tick in the window, zeros included, so a
	// non-empty array says nothing about traffic. Only a bucket with a request does.
	const hasActual = actualPoints.some((point) =>
		Object.values(point.requests).some((value) => value > 0),
	);
	const effectiveMetric: Metric =
		metric === "actual" && !hasActual ? "configured" : metric;

	const instanceVersion = useMemo(() => {
		const map = new Map<string, string>();
		for (const row of instances) map.set(row.id, row.version);
		return map;
	}, [instances]);

	/** Weights are keyed by instance id on the wire; tracks are per version. */
	const toVersions = useCallback(
		(weights: Record<string, number>): Record<string, number> => {
			const merged: Record<string, number> = {};
			for (const [instanceId, value] of Object.entries(weights)) {
				// A weight key whose instance row is gone (pruned, or a stale target map) is
				// not a version: folding it in would put an instance id on the version axis.
				const version = instanceVersion.get(instanceId);
				if (!version) continue;
				merged[version] = (merged[version] ?? 0) + value;
			}
			return merged;
		},
		[instanceVersion],
	);

	const configuredPoints = useMemo(() => {
		const open = deployments.find(
			(deployment) => !isTerminalDeployment(deployment.state),
		);
		const history = open?.weightHistory ?? [];
		if (history.length > 0) {
			// A time axis must run left to right; the API does not guarantee history order.
			return history
				.map((snapshot) => ({
					at: snapshot.at,
					weights: toVersions(snapshot.weights),
				}))
				.sort((left, right) => left.at - right.at);
		}
		// A terminal deployment's `targetWeights` is the last plan it applied, not the
		// weights in force: failing or rolling back restores the source version but leaves
		// the field at the abandoned stage. Live instance rows hold the applied weights.
		const live: Record<string, number> = {};
		for (const row of instances) live[row.id] = row.weight;
		if (Object.values(live).some((value) => value > 0)) {
			const at = deployments[0]?.updatedAt ?? Math.floor(Date.now() / 1000);
			return [{ at, weights: toVersions(live) }];
		}
		const single = deployments.find(
			(deployment) => Object.keys(deployment.targetWeights ?? {}).length > 0,
		);
		return single
			? [{ at: single.updatedAt, weights: toVersions(single.targetWeights) }]
			: [];
	}, [deployments, instances, toVersions]);


	const sharesByAt = useMemo(() => {
		const map = new Map<number, Map<string, number>>();
		for (const point of configuredPoints) {
			map.set(point.at, normalizedShares(point.weights));
		}
		return map;
	}, [configuredPoints]);

	const configuredAt = useMemo(() => {
		const sorted = [...sharesByAt.entries()].sort(
			([left], [right]) => left - right,
		);
		return (at: number): Map<string, number> => {
			let found: Map<string, number> | undefined;
			for (const [key, shares] of sorted) {
				if (key <= at) found = shares;
				else break;
			}
			// Nothing is known yet: returning the earliest snapshot would present a later
			// weight change as the setting that was in force for this bucket.
			return found ?? new Map<string, number>();
		};
	}, [sharesByAt]);

	const versions = useMemo(() => {
		const names = new Set<string>();
		for (const point of configuredPoints) {
			for (const [version, value] of Object.entries(point.weights)) {
				if (value > 0) names.add(version);
			}
		}
		for (const point of actualPoints) {
			for (const version of Object.keys(point.requests)) names.add(version);
		}
		for (const row of instances) names.add(row.version);
		for (const deployment of deployments) {
			if (deployment.fromVersion) names.add(deployment.fromVersion);
			names.add(deployment.toVersion);
		}
		return [...names].sort((left, right) =>
			right.localeCompare(left, undefined, { numeric: true }),
		);
	}, [configuredPoints, actualPoints, instances, deployments]);

	const activeInstancesByVersion = useMemo(() => {
		const counts = new Map<string, number>();
		for (const row of instances) {
			if (row.weight > 0) {
				counts.set(row.version, (counts.get(row.version) ?? 0) + 1);
			}
		}
		return counts;
	}, [instances]);

	const rows = useMemo<TimelineRow[]>(() => {
		if (effectiveMetric === "actual") {
			return actualPoints.map((point) => ({
				label: shortTime(point.at),
				at: point.at,
				values: point.requests,
			}));
		}
		return configuredPoints.map((point) => ({
			label: shortTime(point.at),
			at: point.at,
			values: Object.fromEntries(sharesByAt.get(point.at) ?? new Map()),
		}));
	}, [effectiveMetric, actualPoints, configuredPoints, sharesByAt]);

	const metricLabel = effectiveMetric === "actual" ? "实际请求数" : "配置权重";
	const unit = effectiveMetric === "actual" ? `${interval}s 请求数` : "权重";
	// The sentence must describe what the chart is drawing, not what is available: an
	// operator reading the configured view should not be told about request counts.
	const subCopy =
		effectiveMetric === "actual"
			? `实际请求数取最近 ${traffic?.minutes ?? 15} 分钟、每 ${interval} 秒桶的完成数量；长请求会跨桶完成。面积为各版本请求数堆叠，顶部是总数。`
			: hasActual
				? "配置权重取最近 24 小时的部署阶段（进行中的部署会回看到它的开始时间，最多 7 天）；面积为各版本权重堆叠，顶部是 100%。"
				: trafficFailed
					? "实际流量加载失败；当前显示配置权重。"
					: trafficLoaded
						? "当前窗口内没有完成的请求；当前显示配置权重。"
						: "正在载入实际流量采样；当前显示配置权重。";

	const ariaLabel = `版本部署时间轴；${metricLabel}；${versions
		.map((version) => {
			const total = rows.reduce(
				(sum, row) => sum + (row.values[version] ?? 0),
				0,
			);
			// Requests accumulate across buckets; shares do not, so report the latest.
			const latest = rows.at(-1)?.values[version] ?? 0;
			const value =
				effectiveMetric === "actual"
					? `${displayNumber(total)} 请求`
					: `${displayNumber(latest)}%`;
			return `${version} ${value}`;
		})
		.join("，")}`;

	const empty = rows.length === 0;

	return (
		<section className="surface panel core-fleet-summary">
			<header className="core-fleet-summary-header">
				<div>
					<h2>部署进度</h2>
					<p className="muted">{subCopy}</p>
				</div>
				<div className="core-fleet-summary-controls">
					{hasActual ? (
						<SegmentedTabs
							value={effectiveMetric}
							onChange={(value) => setMetric(value as Metric)}
							ariaLabel="部署进度指标"
							options={[
								{ value: "actual", label: "实际请求数" },
								{ value: "configured", label: "配置权重" },
							]}
						/>
					) : null}
					<Button
						variant="secondary"
						size="sm"
						onClick={() => onNavigate(systemSettingsCoreDeploymentsPath())}
					>
						查看全部部署记录
					</Button>
				</div>
			</header>

			{versions.length > 0 ? (
				<div className="deploy-timeline">
					<ul className="deploy-legend">
						{versions.map((version, index) => {
							const status = coreStatusForVersion({
								version,
								instances,
								deployments,
							});
							const active = activeInstancesByVersion.has(version);
							return (
								<li key={version} className="deploy-legend-item">
									<span
										className="deploy-legend-swatch"
										style={{ background: trackColor(index) }}
										aria-hidden="true"
									/>
									<span className="core-fleet-legend-version">{version}</span>
									{active ? (
										<span className="muted tabular-nums">
											{activeInstancesByVersion.get(version) ?? 0} 实例
										</span>
									) : null}
									<StatusBadge tone={coreStatusTone(status)}>
										{coreStatusLabels[status]}
									</StatusBadge>
								</li>
							);
						})}
					</ul>
					{empty ? (
						<p className="muted core-fleet-summary-empty">
							{effectiveMetric === "configured"
								? "最近窗口内没有部署阶段权重样本。"
								: "暂无实际流量记录。"}
						</p>
					) : (
						<DeploymentTimeline
							rows={rows}
							versions={versions}
							metric={effectiveMetric}
							interval={interval}
							ariaLabel={ariaLabel}
							configuredAt={configuredAt}
						/>
					)}
				</div>
			) : (
				<p className="muted core-fleet-summary-empty">
					{trafficFailed
						? "实际流量加载失败。"
						: effectiveMetric === "actual"
							? "暂无实际流量记录。"
							: trafficLoaded
								? "最近窗口内没有部署阶段权重样本。"
								: "正在载入实际流量采样…"}
				</p>
			)}

			{versions.length > 0 && !empty && effectiveMetric === "actual" ? (
				<p className="muted core-fleet-summary-footnote">
					每点是一个 {interval}s
					桶的完成请求数，按阶梯显示、不插值；长请求会跨桶完成。悬停查看设定比例。
				</p>
			) : null}

			{versions.length > 0 && !empty ? (
				<details className="core-fleet-summary-details">
					<summary className="muted">查看时间轴数据</summary>
					<div className="table-scroll mt-2 max-h-64 overflow-y-auto">
						<table>
							<caption>版本部署时间轴</caption>
							<thead>
								<tr>
									<th>时间</th>
									<th>版本</th>
									<th>{unit}</th>
								</tr>
							</thead>
							<tbody>
								{rows.flatMap((row) =>
									versions
										.filter((version) => (row.values[version] ?? 0) > 0)
										.map((version) => (
											<tr key={`${row.at}:${version}`}>
												<td>{row.label}</td>
												<td>
													<code>{version}</code>
												</td>
												<td>
													{effectiveMetric === "actual"
														? displayNumber(row.values[version] ?? 0)
														: `${displayNumber(row.values[version] ?? 0)}%`}
												</td>
											</tr>
										)),
								)}
							</tbody>
						</table>
					</div>
				</details>
			) : null}
		</section>
	);
}
