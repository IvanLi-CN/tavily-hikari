import { ChevronDown, ChevronRight } from "lucide-react";
import { Fragment, useEffect, useMemo, useRef, useState } from "react";

import { StatusBadge } from "../../components/StatusBadge";
import { Button } from "../../components/ui/button";
import {
	Table,
	TableBody,
	TableCell,
	TableHead,
	TableHeader,
	TableRow,
} from "../../components/ui/table";
import {
	Tooltip,
	TooltipContent,
	TooltipProvider,
	TooltipTrigger,
} from "../../components/ui/tooltip";
import type { CoreAction } from "./actions";
import type {
	CoreDeployment,
	CoreInstance,
	CoreSpool,
	CoreVersion,
} from "./api";
import {
	compareVersionsDesc,
	coreStatusForVersion,
	coreStatusLabels,
	coreStatusTone,
	hasSpoolDrainProof,
	isDrainable,
	pruneBlock,
} from "./status";

const PAGE_SIZE = 10;

function formatTime(epoch: number | null | undefined): string {
	if (epoch == null) return "—";
	return new Date(epoch * 1000).toLocaleString("zh-CN", { hour12: false });
}

function formatBytes(bytes: number): string {
	if (bytes < 1024) return `${bytes} B`;
	if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
	return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

interface VersionInventoryProps {
	versions: CoreVersion[];
	instances: CoreInstance[];
	deployments: CoreDeployment[];
	spool: CoreSpool[];
	openDeployment: CoreDeployment | null;
	onAction: (action: CoreAction, opener: HTMLButtonElement) => void;
}

/**
 * One row per core version, with its instances as expandable children.
 *
 * A separate instance table could not answer "which instances serve this version and is
 * it taking traffic"; keeping the instance inside its version makes that the first thing
 * a row shows.
 */
export default function VersionInventory({
	versions,
	instances,
	deployments,
	spool,
	openDeployment,
	onAction,
}: VersionInventoryProps): JSX.Element {
	const [page, setPage] = useState(1);
	// REQ-CF-003: only versions that currently carry traffic open on first render. Seeding
	// from the props keeps a first load from dumping every historical instance row.
	const [collapsed, setCollapsed] = useState<Set<string>>(() => {
		const active = new Set(
			instances
				.filter((instance) => instance.weight > 0)
				.map((instance) => instance.version),
		);
		return new Set(
			versions
				.filter((version) => !active.has(version.version))
				.map((version) => version.version),
		);
	});
	const seenActive = useRef<Set<string>>(new Set());
	const spoolByInstance = useMemo(
		() => new Map(spool.map((row) => [row.instanceId, row])),
		[spool],
	);

	const ordered = useMemo(
		() =>
			[...versions].sort((left, right) => {
				const byVersion = compareVersionsDesc(left.version, right.version);
				if (byVersion !== 0) return byVersion;
				if (right.registeredAt !== left.registeredAt) {
					return right.registeredAt - left.registeredAt;
				}
				return left.version.localeCompare(right.version);
			}),
		[versions],
	);

	// A changed version set means the operator is looking at a new page of results; keeping
	// the old page number would show an empty list.
	const signature = ordered.map((row) => row.version).join("|");
	const lastSignature = useRef(signature);
	useEffect(() => {
		if (lastSignature.current !== signature) {
			lastSignature.current = signature;
			setPage(1);
		}
	}, [signature]);

	const pageCount = Math.max(1, Math.ceil(ordered.length / PAGE_SIZE));
	useEffect(() => {
		if (page > pageCount) setPage(pageCount);
	}, [page, pageCount]);

	// Active versions open themselves the first time they appear, then respect the
	// operator's toggle: a poll must not re-expand a row they just collapsed.
	useEffect(() => {
		for (const version of ordered) {
			const isActive = instances.some(
				(instance) =>
					instance.version === version.version && instance.weight > 0,
			);
			if (isActive && !seenActive.current.has(version.version)) {
				seenActive.current.add(version.version);
				setCollapsed((current) => {
					if (!current.has(version.version)) return current;
					const next = new Set(current);
					next.delete(version.version);
					return next;
				});
			}
		}
	}, [ordered, instances]);

	// Clamp for this render: the shrink effect runs after commit, and slicing with a stale
	// page would paint one empty table and an out-of-range pager label first.
	const currentPage = Math.min(page, pageCount);
	const visible = ordered.slice(
		(currentPage - 1) * PAGE_SIZE,
		currentPage * PAGE_SIZE,
	);

	function toggle(version: string) {
		setCollapsed((current) => {
			const next = new Set(current);
			if (next.has(version)) next.delete(version);
			else next.add(version);
			return next;
		});
	}

	function instanceSpool(instance: CoreInstance): CoreSpool {
		return spoolByInstance.get(instance.id) ?? instance.spool;
	}

	if (ordered.length === 0) {
		return (
			<div className="core-fleet-empty">
				<h3>暂无核心版本</h3>
				<p className="muted">登记镜像、协议和配置 Schema 范围后开始部署。</p>
				<Button
					onClick={(event) =>
						onAction({ kind: "register" }, event.currentTarget)
					}
				>
					登记版本
				</Button>
			</div>
		);
	}

	return (
		<div className="surface panel core-fleet-inventory">
			<div className="core-fleet-inventory-toolbar">
				<span className="muted">{ordered.length} 个版本</span>
				<Button
					variant="secondary"
					onClick={(event) =>
						onAction({ kind: "register" }, event.currentTarget)
					}
				>
					登记版本
				</Button>
			</div>
			<Table
				density="compact"
				className="core-fleet-versions-table table-fixed"
			>
				<colgroup>
					<col className="core-fleet-col-version" />
					<col className="core-fleet-col-image" />
					<col className="core-fleet-col-protocol" />
					<col className="core-fleet-col-instances" />
					<col className="core-fleet-col-status" />
					<col className="core-fleet-col-actions" />
				</colgroup>
				<TableHeader>
					<TableRow>
						<TableHead>版本</TableHead>
						<TableHead>镜像</TableHead>
						<TableHead>协议 / Schema</TableHead>
						<TableHead>实例</TableHead>
						<TableHead>状态</TableHead>
						<TableHead>操作</TableHead>
					</TableRow>
				</TableHeader>
				<TableBody>
					{visible.map((version) => {
						const mine = instances.filter(
							(instance) => instance.version === version.version,
						);
						const activeCount = mine.filter(
							(instance) => instance.weight > 0,
						).length;
						const alreadyActive = mine.some(
							(instance) => instance.desiredState === "active",
						);
						const deployBlocked = openDeployment !== null || alreadyActive;
						const status = coreStatusForVersion({
							version,
							instances,
							deployments,
						});
						const isOpen = !collapsed.has(version.version);
						const lastDeployment = deployments.find(
							(deployment) =>
								deployment.toVersion === version.version ||
								deployment.fromVersion === version.version,
						);
						return (
							<Fragment key={version.version}>
								<TableRow>
									<TableCell>
										<button
											type="button"
											className="core-fleet-row-toggle"
											aria-expanded={isOpen}
											onClick={() => toggle(version.version)}
										>
											{isOpen ? (
												<ChevronDown
													aria-hidden="true"
													className="core-fleet-row-toggle-icon"
													size={16}
													strokeWidth={2.25}
												/>
											) : (
												<ChevronRight
													aria-hidden="true"
													className="core-fleet-row-toggle-icon"
													size={16}
													strokeWidth={2.25}
												/>
											)}
											<span className="core-fleet-version">
												{version.version}
											</span>
										</button>
										<div className="muted core-fleet-subtext">
											{formatTime(version.registeredAt)}
										</div>
									</TableCell>
									<TableCell>
										<TooltipProvider delayDuration={200}>
											<Tooltip>
												<TooltipTrigger asChild>
													<div className="core-fleet-image truncate">
														{version.image}
													</div>
												</TooltipTrigger>
												<TooltipContent>{version.image}</TooltipContent>
											</Tooltip>
											<Tooltip>
												<TooltipTrigger asChild>
													<div className="muted core-fleet-subtext core-fleet-digest truncate">
														{version.imageDigest ?? "未登记 digest"}
													</div>
												</TooltipTrigger>
												<TooltipContent>
													<span className="break-all">
														{version.imageDigest ?? "未登记 digest"}
													</span>
												</TooltipContent>
											</Tooltip>
										</TooltipProvider>
									</TableCell>
									<TableCell>
										{version.protocolMin === version.protocolMax
											? `协议 ${version.protocolMin}`
											: `协议 ${version.protocolMin}–${version.protocolMax}`}
										<div className="muted core-fleet-subtext">
											Schema {version.configSchemaMin}–{version.configSchemaMax}
										</div>
									</TableCell>
									<TableCell>
										<span>
											活跃 {activeCount} / 共 {mine.length}
										</span>
									</TableCell>
									<TableCell>
										<StatusBadge tone={coreStatusTone(status)}>
											{coreStatusLabels[status]}
										</StatusBadge>
										<div className="muted core-fleet-subtext">
											{lastDeployment
												? formatTime(lastDeployment.updatedAt)
												: "—"}
										</div>
									</TableCell>
									<TableCell>
										<div className="core-fleet-actions">
											<Button
												size="sm"
												// The control plane rejects a second cutover to a version that still
												// owns active replicas, whatever their weight: a version left at
												// weight zero by a failed warm-up is refused too, so the button must
												aria-disabled={deployBlocked}
												className={deployBlocked ? "core-fleet-action-blocked" : undefined}
												title={
													openDeployment
														? "已有部署正在进行。"
														: alreadyActive
															? "该版本仍有活跃实例。"
															: undefined
												}
												onClick={(event) => {
													if (deployBlocked) return;
													onAction(
														{ kind: "deploy", version },
														event.currentTarget,
													);
												}}
											>
												开始部署
											</Button>
											<Button
												size="sm"
												variant="secondary"
												onClick={(event) =>
													onAction(
														{ kind: "pull", version },
														event.currentTarget,
													)
												}
											>
												拉取镜像
											</Button>
										</div>
									</TableCell>
								</TableRow>
								{isOpen && mine.length === 0 && (
									<TableRow key={`${version.version}-empty`}>
										<TableCell colSpan={6} className="muted">
											该版本暂无实例。
										</TableCell>
									</TableRow>
								)}
								{isOpen &&
									mine.map((instance) => {
										const counters = instanceSpool(instance);
										const pruned = pruneBlock(instance);
										return (
											<TableRow
												key={instance.id}
												className="core-fleet-instance-row"
											>
												{/* One spanning cell: the columns above describe a version, and
                            reusing them for an instance would put weight under "image". */}
												<TableCell colSpan={6}>
													<div className="core-fleet-instance">
														<div className="core-fleet-instance-identity">
															<code className="core-fleet-instance-name">
																{instance.containerName}
															</code>
															<span className="muted">{instance.state}</span>
														</div>
														<dl className="core-fleet-instance-fields">
															<div>
																<dt>权重</dt>
																<dd>{instance.weight}</dd>
															</div>
															<div>
																<dt>在途</dt>
																<dd>{instance.inflight}</dd>
															</div>
															<div>
																<dt>配置 revision</dt>
																<dd>{instance.configRevision}</dd>
															</div>
															<div>
																<dt>来源</dt>
																<dd>{instance.configSource ?? "—"}</dd>
															</div>
															<div>
																<dt>Spool 未确认</dt>
																<dd>
																	{counters.unackedEvents} ·{" "}
																	{formatBytes(counters.bytes)} · 丢弃{" "}
																	{counters.droppedTotal}
																</dd>
															</div>
															<div>
																<dt>最近心跳</dt>
																<dd>{formatTime(instance.lastHeartbeatAt)}</dd>
															</div>
															<div>
																<dt>清零证明</dt>
																<dd>
																	{hasSpoolDrainProof(instance)
																		? "已取得"
																		: "缺少排水后清零证明"}
																{instance.cleanupBlockedAt != null ? (
																	<span className="core-fleet-proof-note">
																		清理被拒于 {formatTime(instance.cleanupBlockedAt)}
																	</span>
																) : null}
																</dd>
															</div>
														</dl>
														<div className="core-fleet-actions">
															<Button
																size="sm"
																variant="secondary"
																title={
																	isDrainable(instance)
																		? undefined
																		: "实例已不能排水。"
																}
																aria-disabled={!isDrainable(instance)}
																className={!isDrainable(instance) ? "core-fleet-action-blocked" : undefined}
																onClick={(event) => {
																	if (!isDrainable(instance)) return;
																	onAction(
																		{ kind: "drain", instance },
																		event.currentTarget,
																	);
																}}
															>
																排水
															</Button>
															<Button
																size="sm"
																variant="secondary"
																// `draining` is a desired state, never a container state: gating on
																// `state` left the button permanently unreachable.
																aria-disabled={instance.desiredState !== "draining"}
															className={instance.desiredState !== "draining" ? "core-fleet-action-blocked" : undefined}
																title={
																	instance.desiredState !== "draining"
																		? "实例已不在排水状态。"
																		: undefined
																}
															onClick={(event) => {
																if (instance.desiredState !== "draining") return;
																	onAction(
																		{ kind: "force", instance },
																		event.currentTarget,
																);
															}}
															>
																强制排水
															</Button>
															<Button
																size="sm"
																variant="secondary"
																aria-disabled={Boolean(pruned)}
																className={pruned ? "core-fleet-action-blocked" : undefined}
																title={pruned}
																onClick={(event) => {
																if (pruned) return;
																	onAction(
																		{ kind: "prune", instance },
																		event.currentTarget,
																);
																}}
															>
																清理
															</Button>
														</div>
													</div>
												</TableCell>
											</TableRow>
										);
									})}
							</Fragment>
						);
					})}
				</TableBody>
			</Table>
			{pageCount > 1 && (
				<nav className="core-fleet-pager" aria-label="版本分页">
					<Button
						size="sm"
						variant="secondary"
						disabled={currentPage <= 1}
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
						disabled={currentPage >= pageCount}
						onClick={() =>
							setPage((current) => Math.min(pageCount, current + 1))
						}
					>
						下一页
					</Button>
				</nav>
			)}
		</div>
	);
}
