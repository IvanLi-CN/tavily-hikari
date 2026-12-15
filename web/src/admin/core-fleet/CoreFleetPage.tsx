import { useCallback, useRef, useState } from "react";

import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import SegmentedTabs from "../../components/ui/SegmentedTabs";
import type { CoreTab } from "../routes";
import { systemSettingsCorePath } from "../routes";
import CoreActionDialog, { type CoreAction, coreError } from "./actions";
import {
	type CoreSnapshot,
	corePollingMs,
	coreTrafficPollingMs,
	fetchCoreSnapshot,
	fetchCoreTraffic,
	type TrafficSeries,
} from "./api";
import DeploymentSummary from "./DeploymentSummary";
import { pruneBlock } from "./status";
import { useCorePolling } from "./useCorePolling";
import VersionInventory from "./VersionInventory";
import "./core-fleet.css";

interface CoreFleetPageProps {
	tab: CoreTab;
	onNavigate: (path: string) => void;
}

const tabOptions: ReadonlyArray<{ value: CoreTab; label: string }> = [
	{ value: "instances", label: "部署进度" },
	{ value: "inventory", label: "核心实例与版本" },
];

/**
 * The kernel console: deployment progress and the version inventory.
 *
 * The reference layout stacked all three as anchored cards on one page; here they are
 * tabs, so the tab is part of the path and a link can point at one of them.
 */
export default function CoreFleetPage({
	tab,
	onNavigate,
}: CoreFleetPageProps): JSX.Element {
	const snapshot = useCorePolling<CoreSnapshot>(
		fetchCoreSnapshot,
		corePollingMs,
	);
	const traffic = useCorePolling<TrafficSeries>(
		fetchCoreTraffic,
		coreTrafficPollingMs,
		snapshot.data?.fleetAvailable === true,
	);
	const [action, setAction] = useState<CoreAction | null>(null);
	const [actionBlock, setActionBlock] = useState<string | undefined>(undefined);
	const [receipt, setReceipt] = useState("");
	const opener = useRef<HTMLButtonElement | null>(null);
	const pageRef = useRef<HTMLDivElement | null>(null);

	function open(next: CoreAction, button: HTMLButtonElement) {
		opener.current = button;
		setReceipt("");
		setActionBlock(blockFor(next));
		setAction(next);
	}

	const restoreFocus = useCallback(() => {
		const target = opener.current;
		if (target?.isConnected && !target.disabled) target.focus();
		// A poll can disable the trigger while the dialog is open, and no element carries
		// `page-title`: land on the console instead of dropping focus to the document body.
		else pageRef.current?.focus();
	}, []);

	const data = snapshot.data;
	const openDeployment = data?.openDeployment ?? null;

	// The block reason is frozen when the dialog opens: a poll landing between opening and
	// confirming must not silently change what the operator is about to approve.
	function blockFor(active: CoreAction): string | undefined {
		if (!data) return "无法确认最新核心状态。请刷新后重试。";
		if (active.kind === "deploy" && openDeployment) return "已有部署正在进行。";
		if ("instance" in active) {
			const row = data.instances.find(
				(instance) => instance.id === active.instance.id,
			);
			if (!row) return "目标实例已不存在。";
			if (active.kind === "prune") {
				// One rule for the button, the dialog and the server: a local copy here had
				// drifted stricter and made legacy rows impossible to prune from the console.
				const blocked = pruneBlock(row);
				if (blocked) return blocked;
			}
			if (
				active.kind === "drain" &&
				!["running", "ready", "draining"].includes(row.state)
			) {
				return "实例已不能排水。";
			}
			// `draining` is a routing intent, not a container state: the container keeps
			// reporting `running` while it drains. Gating on `state` made the one control
			// that rescues a stuck drain permanently unreachable.
			if (active.kind === "force" && row.desiredState !== "draining") {
				return "实例已不在排水状态，无法强制排水。";
			}
		}
		return undefined;
	}

	if (snapshot.loading && !data) {
		return <p className="muted">正在加载内核状态…</p>;
	}
	if (snapshot.error && !data) {
		return (
			<Alert variant="destructive">
				<AlertTitle>内核状态加载失败</AlertTitle>
				<AlertDescription>{coreError(snapshot.error)}</AlertDescription>
				<Button variant="secondary" size="sm" onClick={snapshot.reload}>
					重试
				</Button>
			</Alert>
		);
	}
	if (data && !data.fleetAvailable) {
		return (
			<div className="surface panel core-fleet-unavailable">
				<h2>当前角色不支持内核运维</h2>
				<p className="muted">
					控制面没有配置核心实例编排能力。请以 control 角色启动，并配置 Docker
					与 Caddy 的连接。
				</p>
			</div>
		);
	}

	return (
		<div className="core-fleet-page" ref={pageRef} tabIndex={-1}>
			<header className="core-fleet-header">
				{/* The module header already renders the page title; this strip only adds tabs. */}
				<SegmentedTabs
					value={tab}
					onChange={(next) =>
						onNavigate(systemSettingsCorePath(next as CoreTab))
					}
					ariaLabel="内核子界面"
					options={tabOptions}
				/>
			</header>

			{receipt && (
				<p role="status" className="muted core-fleet-receipt">
					{receipt}
				</p>
			)}
			{snapshot.error && (
				<Alert variant="warning">
					<AlertTitle>刷新失败，显示的是上次成功的数据</AlertTitle>
					<AlertDescription>{coreError(snapshot.error)}</AlertDescription>
				</Alert>
			)}
			{traffic.error && (
				<Alert variant="warning">
					<AlertTitle>实际流量加载失败</AlertTitle>
					<AlertDescription>{coreError(traffic.error)}</AlertDescription>
				</Alert>
			)}

			{tab === "instances" && data && (
				<DeploymentSummary
					onNavigate={onNavigate}
					instances={data.instances}
					deployments={data.deployments}
					traffic={traffic.data}
					trafficLoaded={!traffic.loading}
					trafficFailed={traffic.error !== undefined}
				/>
			)}

			{tab === "inventory" && data && (
				<VersionInventory
					versions={data.versions}
					instances={data.instances}
					deployments={data.deployments}
					spool={data.spool}
					openDeployment={openDeployment}
					onAction={open}
				/>
			)}

			{action && (
				<CoreActionDialog
					action={action}
					block={actionBlock}
					maxReplicas={data?.deploymentPolicy?.maxReplicas ?? 8}
					onClose={() => setAction(null)}
					onRestoreFocus={restoreFocus}
					onReceipt={(next) => {
						setReceipt(next);
						snapshot.reload();
					}}
				/>
			)}
		</div>
	);
}
