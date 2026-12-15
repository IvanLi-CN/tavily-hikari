import { useEffect, useMemo, useRef, useState } from "react";
import { StatusBadge } from "../../components/StatusBadge";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import {
	Table,
	TableBody,
	TableCell,
	TableHead,
	TableHeader,
	TableRow,
} from "../../components/ui/table";
import { systemSettingsCorePath } from "../routes";
import { coreError } from "./actions";
import type { CoreDeployment } from "./api";
import {
	type CoreSnapshot,
	coreApi,
	corePollingMs,
	fetchCoreSnapshot,
} from "./api";
import { isTerminalDeployment } from "./status";
import { useCorePolling } from "./useCorePolling";
import "./core-fleet.css";

/** What a record with no error is waiting on, or "—" when nothing is pending. */
function waitingLabel(state: string): string {
	switch (state) {
		case "pending":
		case "warming":
			return "等待实例就绪";
		case "ready":
			return "等待切换权重";
		case "shifting":
			return "等待阶段驻留结束";
		case "draining_old":
			return "等待旧版本排水";
		case "rolling_back":
			return "正在回滚";
		default:
			return "—";
	}
}

const PAGE_SIZE = 10;

function stateLabel(state: string): string {
	switch (state) {
		case "pending":
			return "待启动";
		case "warming":
			return "预热中";
		case "ready":
			return "待切换";
		case "shifting":
			return "切换中";
		case "draining_old":
			return "排空旧版本";
		case "completed":
			return "已完成";
		case "failed":
			return "失败";
		case "rolling_back":
			return "回滚中";
		case "rolled_back":
			return "已回滚";
		default:
			return state;
	}
}

function stateTone(
	state: string,
): "success" | "warning" | "error" | "neutral" | "info" {
	if (state === "failed") return "error";
	if (state === "completed") return "success";
	if (state === "rolled_back") return "warning";
	if (state === "ready" || state === "shifting") return "info";
	return "neutral";
}

function formatTime(epoch: number): string {
	return new Date(epoch * 1000).toLocaleString("zh-CN", { hour12: false });
}

/**
 * One line of `version: weight` pairs.
 *
 * The keys are instance ids (`{version}-{nanoid}`) and the nanoid alphabet includes `-`,
 * so splitting the id can return a fragment that appears nowhere else in the console.
 * Resolve the key through the live instance list instead, and fall back to the raw id for
 * rows that have already been pruned.
 */
function weightLine(
	weights: Record<string, number> | null,
	versionOf: Map<string, string>,
): string {
	if (!weights) return "—";
	const entries = Object.entries(weights);
	if (entries.length === 0) return "—";
	return entries
		.map(([id, weight]) => `${versionOf.get(id) ?? id}: ${weight}`)
		.join(" · ");
}

interface CoreDeploymentsPageProps {
	onNavigate: (path: string) => void;
}

/**
 * Deployment records: the full stage history behind the summary.
 *
 * Reached only from the summary. It is not a tab, because the summary already answers
 * "where is the rollout now"; this page is for the one question the summary cannot
 * answer without becoming a table again - what happened, stage by stage.
 */
export default function CoreDeploymentsPage({
	onNavigate,
}: CoreDeploymentsPageProps): JSX.Element {
	const snapshot = useCorePolling<CoreSnapshot>(
		fetchCoreSnapshot,
		corePollingMs,
	);
	const [page, setPage] = useState(1);
	const [pending, setPending] = useState<string | null>(null);
	const [confirming, setConfirming] = useState<string | null>(null);
	// The confirm pair replaces the trigger, so the button that opened it is gone by the
	// time the request settles; keep it to return focus instead of dropping to the body.
	const rollbackTrigger = useRef<HTMLButtonElement | null>(null);
	const [receipt, setReceipt] = useState<string | null>(null);
	const [failure, setFailure] = useState<string | null>(null);

	async function run(id: string, action: () => Promise<string>) {
		setPending(id);
		setFailure(null);
		// A success line from an earlier row would otherwise read as this action's result.
		setReceipt(null);
		try {
			setReceipt(await action());
			snapshot.reload();
		} catch (error) {
			setFailure(coreError(error));
		} finally {
			setPending(null);
			setConfirming(null);
			queueMicrotask(() => rollbackTrigger.current?.focus());
		}
	}

	const deployments = useMemo(
		() => snapshot.data?.deployments ?? [],
		[snapshot.data],
	);
	const versionOf = useMemo(
		() =>
			new Map(
				(snapshot.data?.instances ?? []).map((row) => [row.id, row.version]),
			),
		[snapshot.data],
	);
	const pageCount = Math.max(1, Math.ceil(deployments.length / PAGE_SIZE));

	useEffect(() => {
		if (page > pageCount) setPage(pageCount);
	}, [page, pageCount]);

	// Clamp in render: a deployment ageing out shrinks the list, and one commit must not
	// paint an empty page under a page number that no longer exists.
	const currentPage = Math.min(page, pageCount);
	const visible = deployments.slice(
		(currentPage - 1) * PAGE_SIZE,
		currentPage * PAGE_SIZE,
	);

	// Every branch keeps the way back to the kernel page open: the unavailable case is
	// exactly the one where an operator cannot find it any other way.
	const header = (
		<header className="core-fleet-header">
			<p className="muted">按创建时间倒序，仅保留最近 100 条部署记录。</p>
			<Button
				variant="secondary"
				size="sm"
				onClick={() => onNavigate(systemSettingsCorePath("instances"))}
			>
				返回内核
			</Button>
		</header>
	);

	if (snapshot.loading && !snapshot.data) {
		return (
			<div className="core-fleet-page">
				{header}
				<p className="muted">正在加载部署记录…</p>
			</div>
		);
	}
	if (snapshot.error && !snapshot.data) {
		return (
			<div className="core-fleet-page">
				{header}
				<Alert variant="destructive">
					<AlertTitle>部署记录加载失败</AlertTitle>
					<AlertDescription>{coreError(snapshot.error)}</AlertDescription>
					<Button variant="secondary" size="sm" onClick={snapshot.reload}>
						重试
					</Button>
				</Alert>
			</div>
		);
	}
	if (snapshot.data && !snapshot.data.fleetAvailable) {
		return (
			<div className="core-fleet-page">
				{header}
				<div className="surface panel core-fleet-unavailable">
					<h2>当前角色不支持内核运维</h2>
					<p className="muted">
						控制面没有配置核心实例编排能力。请以 control 角色启动，并配置 Docker
						与 Caddy 的连接。
					</p>
				</div>
			</div>
		);
	}

	return (
		<div className="core-fleet-page">
			{header}

			{snapshot.error ? (
				<p className="muted core-fleet-summary-hint">
					刷新失败，显示的是上次成功的数据。
				</p>
			) : null}
			{receipt ? (
				<p className="core-fleet-receipt" role="status">
					{receipt}
				</p>
			) : null}
			{failure ? (
				<Alert variant="destructive">
					<AlertTitle>操作未完成</AlertTitle>
					<AlertDescription>{failure}</AlertDescription>
				</Alert>
			) : null}

			<section className="surface panel core-fleet-inventory">
				<div className="core-fleet-inventory-toolbar">
					<span className="muted">完整部署阶段、权重与阻塞记录。</span>
					<StatusBadge tone="neutral">{deployments.length} 条</StatusBadge>
				</div>
				{deployments.length === 0 ? (
					<div className="core-fleet-empty">
						<h3>暂无部署记录</h3>
						<p className="muted">登记版本后可开始部署。</p>
					</div>
				) : (
					<>
						<Table density="compact">
							<TableHeader>
								<TableRow>
									<TableHead>部署</TableHead>
									<TableHead>阶段</TableHead>
									<TableHead>权重：目标 → 下一阶段</TableHead>
									<TableHead>阻塞 / 最近错误</TableHead>
									<TableHead>最近更新</TableHead>
									<TableHead>操作</TableHead>
								</TableRow>
							</TableHeader>
							<TableBody>
								{visible.map((deployment: CoreDeployment) => (
									<TableRow key={deployment.id}>
										<TableCell>
											<div>
												{deployment.fromVersion ?? "—"} → {deployment.toVersion}
											</div>
											<div className="muted core-fleet-subtext">
												{deployment.id}
											</div>
										</TableCell>
										<TableCell>
											<StatusBadge tone={stateTone(deployment.state)}>
												{stateLabel(deployment.state)}
											</StatusBadge>
											<div className="muted core-fleet-subtext">
												阶段 {deployment.stage}
											</div>
										</TableCell>
										<TableCell>
											<div className="core-fleet-subtext">
												{weightLine(deployment.targetWeights, versionOf)}
											</div>
											<div className="muted core-fleet-subtext">
												{weightLine(deployment.nextWeights, versionOf)}
											</div>
										</TableCell>
										<TableCell className="break-all">
											{deployment.error ??
												deployment.reason ??
												waitingLabel(deployment.state)}
										</TableCell>
										<TableCell>{formatTime(deployment.updatedAt)}</TableCell>
										<TableCell>
											<div className="core-fleet-row-actions">
												{deployment.state === "ready" ||
												deployment.state === "shifting" ? (
													<Button
														size="sm"
														variant="secondary"
														disabled={pending === deployment.id}
														onClick={() =>
															void run(deployment.id, () =>
																coreApi.shift(deployment.id),
															)
														}
													>
														推进
													</Button>
												) : null}
												{isTerminalDeployment(
													deployment.state,
												) ? null : confirming === deployment.id ? (
													<>
														<Button
															size="sm"
															// The 回滚 button unmounts when the pair swaps in, so focus would
															// fall to the body; land it on the confirm control instead.
															autoFocus
															disabled={pending === deployment.id}
															onClick={() =>
																void run(deployment.id, () =>
																	coreApi.rollback(
																		deployment.id,
																		"运维从部署记录回滚",
																	),
																)
															}
														>
															确认回滚
														</Button>
														<Button
															size="sm"
															variant="ghost"
															disabled={pending !== null}
															onClick={() => setConfirming(null)}
														>
															取消
														</Button>
													</>
												) : (
													<Button
														size="sm"
														variant="secondary"
														onClick={(event) => {
															rollbackTrigger.current = event.currentTarget;
															setConfirming(deployment.id);
														}}
													>
														回滚
													</Button>
												)}
											</div>
										</TableCell>
									</TableRow>
								))}
							</TableBody>
						</Table>
						{pageCount > 1 && (
							<nav className="core-fleet-pager" aria-label="部署记录分页">
								<Button
									size="sm"
									variant="secondary"
									disabled={page <= 1}
									onClick={() => setPage((current) => Math.max(1, current - 1))}
								>
									上一页
								</Button>
								<span className="muted">
									第 {currentPage} / {pageCount} 页
								</span>
								<Button
									size="sm"
									variant="secondary"
									disabled={page >= pageCount}
									onClick={() =>
										setPage((current) => Math.min(pageCount, current + 1))
									}
								>
									下一页
								</Button>
							</nav>
						)}
					</>
				)}
			</section>
		</div>
	);
}
