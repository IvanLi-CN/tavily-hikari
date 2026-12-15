import { useCallback, useEffect, useRef, useState } from "react";

/** A read that has not answered by then counts as failed so the poll can recover. */
const READ_TIMEOUT_MS = 15_000;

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

			// A read that never settles would otherwise pin the slot for the life of the
			// effect: every later tick returns above, `loading` stays true and the page shows
			// a loading state with no retry. Release the slot and surface a retryable
			// failure; `generation` then discards the late reply if it ever arrives.
			const watchdog = window.setTimeout(() => {
				if (cancelled || mine !== generation) return;
				inFlight = false;
				setError(new Error("内核状态读取超时，请重试。"));
				setLoading(false);
			}, Math.max(intervalMs, READ_TIMEOUT_MS));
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
				window.clearTimeout(watchdog);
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
