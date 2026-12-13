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

		// Every request carries the generation it started in. A poll that resolves after a
		// newer one already landed must not overwrite it, and a late failure must not raise
		// an error over a newer success.
		let generation = 0;
		// One request in flight at a time. The generation is bumped when a request starts,
		// so without this a reader slower than `intervalMs` would supersede its own reply on
		// every tick: no result would ever land and `loading` would never clear.
		let inFlight = false;
		setLoading(true);
		async function load() {
			if (document.visibilityState === "hidden") return;
			if (inFlight) return;
			inFlight = true;
			const mine = ++generation;
			try {
				const next = await readRef.current(controller.signal);
				if (cancelled || mine !== generation) return;
				setData(next);
				setError(undefined);
			} catch (cause) {
				if (
					cancelled ||
					mine !== generation ||
					(cause instanceof DOMException && cause.name === "AbortError")
				)
					return;
				setError(cause instanceof Error ? cause : new Error(String(cause)));
			} finally {
				inFlight = false;
				if (!cancelled && mine === generation) setLoading(false);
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
