import { useCallback, useEffect, useRef, useState } from "react";

export interface PolledState<T> {
	data: T | undefined;
	error: Error | undefined;
	loading: boolean;
	reload: () => void;
}

/**
 * Polls one reader while the page is visible.
 *
 * The console has no query library, and the pages that used `setInterval` unconditionally
 * kept fetching in a background tab. Pausing on `visibilitychange` also makes the first
 * load after returning intentional rather than a burst of stale requests.
 */
export function useCorePolling<T>(
	read: (signal: AbortSignal) => Promise<T>,
	intervalMs: number,
	enabled = true,
): PolledState<T> {
	const [data, setData] = useState<T | undefined>(undefined);
	const [error, setError] = useState<Error | undefined>(undefined);
	const [loading, setLoading] = useState(true);
	const [nonce, setNonce] = useState(0);
	const readRef = useRef(read);
	readRef.current = read;

	const reload = useCallback(() => setNonce((value) => value + 1), []);

	useEffect(() => {
		// `nonce` is the reload trigger: changing it re-runs this effect on purpose.
		void nonce;
		if (!enabled) {
			setLoading(false);
			return;
		}
		let cancelled = false;
		const controller = new AbortController();

		async function load() {
			if (document.visibilityState === "hidden") return;
			try {
				const next = await readRef.current(controller.signal);
				if (cancelled) return;
				setData(next);
				setError(undefined);
			} catch (cause) {
				if (
					cancelled ||
					(cause instanceof DOMException && cause.name === "AbortError")
				)
					return;
				setError(cause instanceof Error ? cause : new Error(String(cause)));
			} finally {
				if (!cancelled) setLoading(false);
			}
		}

		void load();
		const timer = window.setInterval(() => void load(), intervalMs);
		const onVisible = () => {
			if (document.visibilityState === "visible") void load();
		};
		document.addEventListener("visibilitychange", onVisible);
		return () => {
			cancelled = true;
			controller.abort();
			window.clearInterval(timer);
			document.removeEventListener("visibilitychange", onVisible);
		};
	}, [enabled, intervalMs, nonce]);

	return { data, error, loading, reload };
}
