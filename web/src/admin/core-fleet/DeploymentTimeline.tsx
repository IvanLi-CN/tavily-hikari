import {
	Area,
	AreaChart,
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

/** Corner radius of the stepped outline, in pixels. */
const STEP_RADIUS = 4;

interface Vertex {
	x: number;
	y: number;
}

/** Rounds every interior corner of an axis-aligned polyline. */
function roundedPath(vertices: Vertex[]): string {
	if (vertices.length === 0) return "";
	const [first] = vertices;
	if (vertices.length === 1) return `M ${first.x} ${first.y}`;
	let path = `M ${first.x} ${first.y}`;
	for (let index = 1; index < vertices.length - 1; index += 1) {
		const previous = vertices[index - 1];
		const corner = vertices[index];
		const next = vertices[index + 1];
		const before = Math.hypot(corner.x - previous.x, corner.y - previous.y);
		const after = Math.hypot(next.x - corner.x, next.y - corner.y);
		const radius = Math.min(STEP_RADIUS, before / 2, after / 2);
		if (radius <= 0.01) {
			path += ` L ${corner.x} ${corner.y}`;
			continue;
		}
		const enterX = corner.x + ((previous.x - corner.x) / before) * radius;
		const enterY = corner.y + ((previous.y - corner.y) / before) * radius;
		const leaveX = corner.x + ((next.x - corner.x) / after) * radius;
		const leaveY = corner.y + ((next.y - corner.y) / after) * radius;
		path += ` L ${enterX} ${enterY} Q ${corner.x} ${corner.y} ${leaveX} ${leaveY}`;
	}
	const last = vertices[vertices.length - 1];
	return `${path} L ${last.x} ${last.y}`;
}

interface Band {
	x: number;
	top: number;
	bottom: number;
}

/**
 * Splits one stacked track into the runs of buckets that actually hold a value.
 *
 * A stacked area draws `0` as a flat segment sitting on top of the series below it, so a
 * bucket with no traffic would repaint that boundary and hide the neighbour's stroke.
 * Drawing one band per non-empty run keeps every version's edge continuous.
 */
function trackRuns(points: Point[], baseLine: Baseline): Band[][] {
	const runs: Band[][] = [];
	let current: Band[] = [];
	for (let index = 0; index < points.length; index += 1) {
		const point = points[index];
		const bottom = bottomAt(baseLine, index, point.y);
		if (Math.abs(point.y - bottom) <= 0.01) {
			if (current.length > 0) {
				// Step geometry: a bucket's value spans to the next bucket's x, so closing the
				// run on the bucket itself would hide its final value and collapse a lone
				// non-zero bucket to a zero-width band.
				const last = current[current.length - 1];
				runs.push([
					...current,
					{ x: point.x, top: last.top, bottom: last.bottom },
				]);
			}
			current = [];
			continue;
		}
		current.push({ x: point.x, top: point.y, bottom });
	}
	if (current.length > 0) {
		// The last run ends on the final tick, which the sentinel row puts on the plot's
		// right edge, so the newest bucket keeps its own interval on screen.
		runs.push(current);
	}
	return runs;
}

/** Stepped outline and the closed band underneath it for one run. */
function runPaths(run: Band[]): { outline: string; area: string } {
	const top: Vertex[] = [{ x: run[0].x, y: run[0].top }];
	for (let index = 1; index < run.length; index += 1) {
		top.push({ x: run[index].x, y: run[index - 1].top });
		top.push({ x: run[index].x, y: run[index].top });
	}
	// The baseline is stepped the same way, walked right to left so the band closes.
	const bottom: Vertex[] = [];
	for (let index = run.length - 1; index >= 1; index -= 1) {
		bottom.push({ x: run[index].x, y: run[index].bottom });
		bottom.push({ x: run[index].x, y: run[index - 1].bottom });
	}
	bottom.push({ x: run[0].x, y: run[0].bottom });
	const outline = roundedPath(top);
	const area = `${outline} ${bottom
		.map((vertex) => `L ${vertex.x} ${vertex.y}`)
		.join(" ")} Z`;
	return { outline, area };
}

interface AreaShapeProps {
	points?: Point[];
	baseLine?: Baseline;
	stroke?: string;
	strokeWidth?: number;
	fill?: string;
	fillOpacity?: number;
}

/** Rounded stepped area: fill and stroke share one path, so no corner pokes out. */
function DeploymentAreaShape(props: AreaShapeProps): JSX.Element {
	const points = props.points ?? [];
	const baseLine = props.baseLine ?? 0;
	return (
		<g>
			{trackRuns(points, baseLine).map((run) => {
				const { outline, area } = runPaths(run);
				return (
					<g key={run[0].x}>
						<path
							d={area}
							fill={props.fill}
							fillOpacity={props.fillOpacity}
							stroke="none"
						/>
						<path
							className="recharts-curve recharts-area-curve"
							d={outline}
							fill="none"
							stroke={props.stroke}
							strokeWidth={props.strokeWidth}
							strokeLinecap="round"
							strokeLinejoin="round"
						/>
					</g>
				);
			})}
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

// A category axis puts the last tick on the plot's right edge, so the newest bucket
// would have no interval to hold its value and a step area would collapse it to a
// line. One sentinel row repeating the last values gives every real bucket a following
// tick; the tooltip ignores it because it carries no observation of its own.
if (chartData.length > 1) {
	const last = chartData[chartData.length - 1];
	const sentinel: Record<string, string | number> = { label: "", at: last.at };
	versions.forEach((_, index) => {
		sentinel[`v${index}`] = last[`v${index}`] ?? 0;
	});
	chartData.push(sentinel);
}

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
							// The sentinel tick carries no observation of its own, so it must not
							// open a tooltip reporting values for a bucket that does not exist.
							const at = rows.find((row) => row.label === label)?.at;
							if (at === undefined) return null;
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
							// Recharts only runs the Area shape for more than one point, so a single
							// bucket needs a mark of its own or the chart renders empty.
							dot={chartData.length === 1 ? { r: 3 } : false}
							shape={<DeploymentAreaShape />}
							isAnimationActive={false}
						/>
					))}
				</AreaChart>
			</ResponsiveContainer>
		</div>
	);
}
