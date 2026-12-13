import { type FormEvent, useState } from "react";

import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "../../components/ui/dialog";
import { Input } from "../../components/ui/input";

import type { CoreVersion } from "./api";
import { coreApi } from "./api";

export type CoreAction =
	| { kind: "register" }
	| { kind: "pull"; version: CoreVersion }
	| { kind: "deploy"; version: CoreVersion }
	| {
			kind: "drain";
			instance: { id: string; containerName: string; state: string };
	  }
	| {
			kind: "force";
			instance: { id: string; containerName: string; state: string };
	  }
	| { kind: "prune"; instance: { id: string; containerName: string } };

const titles: Record<CoreAction["kind"], string> = {
	register: "登记版本",
	pull: "拉取镜像",
	deploy: "开始部署",
	drain: "排水",
	force: "强制排水",
	prune: "清理",
};

const descriptions: Record<CoreAction["kind"], string> = {
	register: "登记镜像、协议版本和配置 Schema 范围。新版本以权重 0 入池。",
	pull: "从镜像仓库拉取并固定 digest，刷新该版本的镜像身份。",
	deploy: "为目标版本创建实例，并以权重 0 开始分阶段切流。",
	drain: "权重归零并等待在途请求与 spool 清零；最后一个实例排水可能返回 503。",
	force: "立即中断在途请求并摘流。原因会写入审计记录。",
	prune:
		"删除已停止实例的容器与宿主状态目录，仅在取得排水后 spool 清零证明后允许。",
};

function target(action: CoreAction): string {
	if ("instance" in action) return action.instance.containerName;
	if ("version" in action) return action.version.version;
	return "";
}

/// Reads a numeric field, treating a cleared input as the default rather than `0`:
/// `Number("")` is `0`, which the server rejects as an invalid protocol or schema range.
function numberField(form: FormData, name: string, fallback: number): number {
	const raw = String(form.get(name) ?? "").trim();
	if (!raw) return fallback;
	const parsed = Number(raw);
	return Number.isFinite(parsed) ? parsed : fallback;
}

/** Message shown when the call fails; the server's error text is the useful part. */
export function coreError(error: unknown): string {
	const raw =
		error && typeof error === "object" && "message" in error
			? String((error as { message: unknown }).message).trim()
			: "";
	if (!raw) return "操作失败，请重试。";
	// Control answers with an ErrorEnvelope and the transport surfaces the raw body, so a
	// plain string return would put JSON in front of the operator.
	let body: unknown;
	try {
		body = JSON.parse(raw);
	} catch {
		return raw;
	}
	if (!body || typeof body !== "object") return raw;
	const { message, details } = body as { message?: unknown; details?: unknown };
	const text =
		typeof message === "string" && message.trim() ? message.trim() : raw;
	const reasons = Array.isArray(details)
		? details.flatMap((detail) => {
				if (!detail || typeof detail !== "object") return [];
				const { path, reason } = detail as { path?: unknown; reason?: unknown };
				const parts = [path, reason].filter(
					(value): value is string => typeof value === "string" && value !== "",
				);
				return parts.length > 0 ? [parts.join(" · ")] : [];
			})
		: [];
	return reasons.length > 0 ? `${text}（${reasons.join("；")}）` : text;
}

interface CoreActionDialogProps {
	action: CoreAction;
	/** Frozen reason the action is unavailable, computed when it was opened. */
	block: string | undefined;
	/** Effective replica cap from the control plane, not the schema's hard limit. */
	maxReplicas: number;
	onClose: () => void;
	onRestoreFocus: () => void;
	onReceipt: (receipt: string) => void;
}

export default function CoreActionDialog({
	action,
	block,
	maxReplicas,
	onClose,
	onRestoreFocus,
	onReceipt,
}: CoreActionDialogProps): JSX.Element {
	const [pending, setPending] = useState(false);
	const [failure, setFailure] = useState<string | undefined>(undefined);
	const [validation, setValidation] = useState("");
	// Force drain is destructive and irreversible mid-flight: confirm it in two steps.
	const [review, setReview] = useState<string | null>(null);

	async function submit(event: FormEvent<HTMLFormElement>) {
		event.preventDefault();
		if (block || pending) return;
		const form = new FormData(event.currentTarget);
		setValidation("");
		setFailure(undefined);

		if (action.kind === "force" && review === null) {
			const reason = String(form.get("reason") ?? "").trim();
			if (!reason) {
				setValidation("强制排水原因不能为空。");
				return;
			}
			setReview(reason);
			return;
		}

		setPending(true);
		try {
			let receipt: string;
			switch (action.kind) {
				case "register": {
					const configSchemaMin = numberField(form, "configSchemaMin", 1);
					const configSchemaMax = numberField(form, "configSchemaMax", 1);
					if (configSchemaMin > configSchemaMax) {
						// Release the dialog: `pending` disables every control and blocks both
						// dismiss paths, so returning with it set would strand the operator.
						setPending(false);
						setValidation("配置 schema 下限不能高于上限。");
						return;
					}
					receipt = await coreApi.registerVersion({
						version: String(form.get("version") ?? "").trim(),
						image: String(form.get("image") ?? "").trim(),
						imageDigest:
							String(form.get("imageDigest") ?? "").trim() || undefined,
						protocolMin: numberField(form, "protocolMin", 1),
						protocolMax: numberField(form, "protocolMax", 1),
						configSchemaMin,
						configSchemaMax,
					});
					break;
				}
				case "pull":
					receipt = await coreApi.pullVersion(action.version.version);
					break;
				case "deploy":
					receipt = await coreApi.deploy({
						toVersion: action.version.version,
						replicas: Math.max(1, numberField(form, "replicas", 1)),
					});
					break;
				case "drain":
					receipt = await coreApi.drain(action.instance.id);
					break;
				case "force":
					receipt = await coreApi.drain(action.instance.id, {
						force: true,
						reason: review ?? String(form.get("reason") ?? ""),
					});
					break;
				case "prune":
					receipt = await coreApi.prune([action.instance.id]);
					break;
			}
			onReceipt(receipt);
			setPending(false);
			onClose();
		} catch (error) {
			setFailure(coreError(error));
			setPending(false);
		}
	}

	const message = block ?? (failure ? undefined : validation);

	return (
		<Dialog
			open
			onOpenChange={(open) => {
				if (!open && !pending) onClose();
			}}
		>
			<DialogContent
				onCloseAutoFocus={(event) => {
					event.preventDefault();
					onRestoreFocus();
				}}
				onEscapeKeyDown={(event) => {
					if (pending) event.preventDefault();
				}}
				onPointerDownOutside={(event) => {
					if (pending) event.preventDefault();
				}}
			>
				<DialogHeader>
					<DialogTitle>{titles[action.kind]}</DialogTitle>
					<DialogDescription>{descriptions[action.kind]}</DialogDescription>
				</DialogHeader>
				{target(action) && (
					<p className="core-fleet-dialog-target">{target(action)}</p>
				)}
				<form onSubmit={submit} className="core-fleet-dialog-form">
					<fieldset disabled={pending} className="core-fleet-dialog-fields">
						{action.kind === "register" && (
							<>
								<label htmlFor="core-version">
									版本
									<Input
										id="core-version"
										name="version"
										required
										placeholder="1.2.3"
									/>
								</label>
								<label htmlFor="core-image">
									镜像
									<Input
										id="core-image"
										name="image"
										required
										placeholder="ghcr.io/owner/hikari:1.2.3"
									/>
								</label>
								<label htmlFor="core-image-digest">
									镜像 digest
									<Input
										id="core-image-digest"
										name="imageDigest"
										placeholder="sha256:…（可留空）"
									/>
								</label>
								<div className="core-fleet-dialog-grid">
									<label htmlFor="core-protocol-min">
										协议下限
										<Input
											id="core-protocol-min"
											name="protocolMin"
											type="number"
											min={1}
											required
											defaultValue={1}
										/>
									</label>
									<label htmlFor="core-protocol-max">
										协议上限
										<Input
											id="core-protocol-max"
											name="protocolMax"
											type="number"
											min={1}
											required
											defaultValue={1}
										/>
									</label>
									<label htmlFor="core-schema-min">
										Schema 下限
										<Input
											id="core-schema-min"
											name="configSchemaMin"
											type="number"
											min={1}
											required
											defaultValue={1}
										/>
									</label>
									<label htmlFor="core-schema-max">
										Schema 上限
										<Input
											id="core-schema-max"
											name="configSchemaMax"
											type="number"
											min={1}
											required
											defaultValue={1}
										/>
									</label>
								</div>
							</>
						)}
						{action.kind === "deploy" && (
							<label htmlFor="core-replicas">
								副本数
								<Input
									id="core-replicas"
									name="replicas"
									type="number"
									min={1}
									max={maxReplicas}
									defaultValue={1}
								/>
							</label>
						)}
						{action.kind === "force" && review === null && (
							<label htmlFor="core-drain-reason">
								强制排水原因
								<Input
									id="core-drain-reason"
									name="reason"
									required
									placeholder="例如：实例卡死，请求超时"
								/>
							</label>
						)}
					</fieldset>
					{review !== null && (
						<p className="core-fleet-dialog-review">强制排水原因：{review}</p>
					)}
					{message && (
						<p role="alert" className="field-error">
							{message}
						</p>
					)}
					{failure && (
						<Alert variant="destructive">
							<AlertTitle>操作失败</AlertTitle>
							<AlertDescription>{failure}</AlertDescription>
						</Alert>
					)}
					<DialogFooter className="core-fleet-dialog-actions">
						{review !== null && (
							<Button
								type="button"
								variant="secondary"
								disabled={pending}
								onClick={() => setReview(null)}
							>
								修改原因
							</Button>
						)}
						<Button
							type="button"
							variant="secondary"
							disabled={pending}
							onClick={onClose}
						>
							取消
						</Button>
						<Button
							type="submit"
							variant="destructive"
							disabled={pending || Boolean(block)}
						>
							{pending
								? "等待服务端回执…"
								: action.kind === "force" && review === null
									? "核对强制排水"
									: `确认${titles[action.kind]}`}
						</Button>
					</DialogFooter>
				</form>
			</DialogContent>
		</Dialog>
	);
}
