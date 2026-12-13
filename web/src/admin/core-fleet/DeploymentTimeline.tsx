import {
	Area,
	AreaChart,
	AreaRevealShape,
	type AreaRevealShapeProps,
	CartesianGrid,
	ResponsiveContainer,
	Tooltip,
	XAxis,
	YAxis,
} from "recharts";

/**
 * Series colours, taken from the dashboard chart palette so the fleet timeline reads like
 * every other chart in the console. Six tracks before the palette repeats.
 */
const seriesColors = [
	["--dashboard-chart-type-api-billable", "#60a5fa"],
	["--dashboard-chart-type-api-non-billable", "#93c5fd"],
	["--dashboard-chart-result-primary-success", "#10b981"],
	["--dashboard-chart-result-secondary-success", "#34d399"],
	["--dashboard-chart-credit-upstream-actual", "hsl(330 81% 60%)"],
	["--dashboard-chart-result-secondary-failure", "#f59e0b"],
] as const;

/**
 * Resolves a theme token to a concrete colour.
 *
 * Theme tokens hold bare HSL components (`214 88% 56%`), and `var()` does not resolve in
 * an SVG presentation attribute, so both forms have to be normalised before they reach
 * `fill`/`stroke`.
 */
function tokenColor(token: string, fallback: string): string {
	if (typeof window === "undefined") return fallback;
	const value = getComputedStyle(document.documentElement)
		.getPropertyValue(token)
		.trim();
	if (!value) return fallback;
	return /^\d/.test(value) ? `hsl(${value})` : value;
}

export function trackColor(index: number): string {
	const [token, fallback] = seriesColors[index % seriesColors.length];
	return tokenColor(token, fallback);
}

interface Point {
	x: number;
	y: number;
}

/**
 * A stacked area's baseline is one bottom coordinate per point, not a single value, so an
 * empty bucket is "top meets its own bottom" rather than "top is zero". The shape comes
 * from recharts so the custom renderer cannot drift from what it is handed.
 */
type Baseline = NonNullable<AreaRevealShapeProps["baseLine"]>;

function bottomAt(baseLine: Baseline, index: number, fallback: number): number {
	if (typeof baseLine === "number") return baseLine;
	const y = baseLine[index]?.y;
	return typeof y === "number" ? y : fallback;
}

/**
 * Step outline for one stacked track, skipping buckets that hold no value.
 *
 * A stacked area draws `0` as a flat segment sitting on top of the series below it, so a
 * bucket with no traffic repaints that boundary and hides the neighbour's stroke. Emitting
 * the path only across non-empty runs keeps each version's edge continuous.
 */
function stepStrokePath(points: Point[], baseLine: Baseline): string {
	let path = "";
	let open = false;
	for (let index = 0; index < points.length; index += 1) {
		const point = points[index];
		const previous = points[index - 1];
		const next = points[index + 1];
		const empty =
			Math.abs(point.y - bottomAt(baseLine, index, point.y)) <= 0.01;
		if (empty) {
			open = false;
			continue;
		}
		if (!open) {
			// Enter from the previous value at this x, then step to this bucket's value.
			path += previous
				? `M ${point.x} ${previous.y} L ${point.x} ${point.y}`
				: `M ${point.x} ${point.y}`;
			open = true;
		} else {
			// Hold the previous value across the gap, then jump: stepAfter, not a ramp.
			path += ` L ${point.x} ${previous.y} L ${point.x} ${point.y}`;
		}
		if (
			next &&
			Math.abs(next.y - bottomAt(baseLine, index + 1, next.y)) <= 0.01
		) {
			path += ` L ${next.x} ${point.y}`;
			open = false;
		}
	}
	return path;
}

interface AreaShapeProps {
	points?: Point[];
	baseLine?: Baseline;
	stroke?: string;
	strokeWidth?: number;
}

/** Area fill, plus the step stroke redrawn so empty buckets cannot erase it. */
function DeploymentAreaShape(props: AreaShapeProps): JSX.Element {
	const points = props.points ?? [];
	const baseLine = props.baseLine ?? 0;
	const path = stepStrokePath(points, baseLine);
	return (
		<g>
			<AreaRevealShape {...props} stroke="none" />
			{path ? (
				<path
					className="recharts-curve recharts-area-curve"
					d={path}
					fill="none"
					stroke={props.stroke}
					strokeWidth={props.strokeWidth}
					strokeLinecap="round"
					strokeLinejoin="round"
				/>
			) : null}
		</g>
	);
}

interface TooltipRow {
	name?: string;
	value?: number | string;
	color?: string;
}

interface DeploymentTooltipProps {
	active?: boolean;
	label?: string | number;
	payload?: readonly TooltipRow[];
	at?: number;
	mode: "actual" | "configured";
	interval: number;
	configuredAt?: (at: number) => Map<string, number>;
}

function displayNumber(value: number): string {
	return value.toLocaleString("zh-CN", { maximumFractionDigits: 2 });
}

function DeploymentTooltip({
	active,
	label,
	payload,
	mode,
	interval,
	configuredAt,
	at,
}: DeploymentTooltipProps): JSX.Element | null {
	const snapshotShares = configuredAt?.(at ?? 0) ?? new Map<string, number>();
	if (!active) return null;
	const rows = Array.from(payload ?? [])
		.map((row) => ({
			name: String(row.name ?? ""),
			value: Number(row.value ?? 0),
			configured: snapshotShares.get(String(row.name ?? "")) ?? 0,
			color: row.color ?? "var(--muted)",
		}))
		.filter(
			(row) => row.value > 0 || (mode === "actual" && row.configured > 0),
		);
	const heading = String(label ?? "");
	if (rows.length === 0) return null;
	return (
		<div className="deploy-tooltip">
			<p className="muted text-xs">{heading}</p>
			<ul>
				{rows.map((row) => (
					<li key={row.name}>
						<span
							className="deploy-legend-swatch"
							style={{ background: row.color }}
							aria-hidden="true"
						/>
						<span className="font-mono text-xs">{row.name}</span>
						<span className="tabular-nums text-xs">
							{mode === "actual"
								? `${displayNumber(row.value)} 请求 / ${interval}s`
								: `${displayNumber(row.value)}%`}
						</span>
						{mode === "actual" && row.configured > 0 ? (
							<span className="muted tabular-nums text-xs">
								设定 {displayNumber(row.configured)}%
							</span>
						) : null}
					</li>
				))}
			</ul>
			{mode === "actual" ? (
				<p className="muted text-xs">
					每 {interval}s 快照的完成请求数；百分比为该快照时刻的设定权重
				</p>
			) : null}
		</div>
	);
}

export interface TimelineRow {
	label: string;
	at: number;
	values: Record<string, number>;
}

interface DeploymentTimelineProps {
	rows: TimelineRow[];
	versions: string[];
	metric: "actual" | "configured";
	interval: number;
	ariaLabel: string;
	configuredAt: (at: number) => Map<string, number>;
}

/**
 * Stacked multi-track timeline for the versions in play.
 *
 * A stacked area is the only shape that answers both questions at once: how much traffic
 * each version holds, and that the sum stays constant through a cutover. Bars would make
 * the total jump; a line per version would hide the total.
 */
export default function DeploymentTimeline({
	rows,
	versions,
	metric,
	interval,
	ariaLabel,
	configuredAt,
}: DeploymentTimelineProps): JSX.Element {
	const chartData = rows.map((row) => {
		const record: Record<string, string | number> = {
			label: row.label,
			at: row.at,
		};
		versions.forEach((version, index) => {
			record[`v${index}`] = row.values[version] ?? 0;
		});
		return record;
	});

	return (
		<div className="deploy-chart" role="img" aria-label={ariaLabel}>
			<ResponsiveContainer width="100%" height="100%">
				<AreaChart
					data={chartData}
					margin={{ left: 4, right: 14, top: 6, bottom: 4 }}
				>
					<CartesianGrid
						vertical={false}
						stroke={tokenColor(
							"--dashboard-chart-grid",
							"hsl(215 16% 78% / 0.18)",
						)}
					/>
					<XAxis
						dataKey="label"
						tick={{
							fontSize: 11,
							fill: tokenColor("--dashboard-chart-tick", "#64748b"),
						}}
						minTickGap={24}
					/>
					<YAxis
						domain={metric === "actual" ? [0, "auto"] : [0, 100]}
						width={52}
						tick={{
							fontSize: 11,
							fill: tokenColor("--dashboard-chart-tick", "#64748b"),
						}}
						tickFormatter={(value: number) =>
							metric === "actual" ? displayNumber(value) : `${value}%`
						}
					/>
					<Tooltip
						filterNull={false}
						content={({ active, label, payload }) => {
							const at = rows.find((row) => row.label === label)?.at ?? 0;
							return (
								<DeploymentTooltip
									active={active}
									label={label}
									payload={payload as readonly TooltipRow[] | undefined}
									mode={metric}
									interval={interval}
									configuredAt={configuredAt}
									at={at}
								/>
							);
						}}
					/>
					{versions.map((version, index) => (
						<Area
							key={version}
							type="stepAfter"
							dataKey={`v${index}`}
							name={version}
							stackId="weights"
							stroke={trackColor(index)}
							fill={trackColor(index)}
							fillOpacity={0.35}
							strokeWidth={2}
							shape={<DeploymentAreaShape />}
							isAnimationActive={false}
						/>
					))}
				</AreaChart>
			</ResponsiveContainer>
		</div>
	);
}
