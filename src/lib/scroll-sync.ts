/**
 * Linked scrolling helpers shared by the editor and preview panes.
 *
 * Near the end of a document the two panes rarely line up (e.g. a tall image on the last
 * line), so once the end of the document is on screen in the driving pane, the following
 * pane eases toward its own end and both reach their ends together.
 */

/** 0 until the end of the document is on screen, rising to 1 at the maximum scroll position. */
export function getScrollEndProgress(scrollTop: number, scrollHeight: number, viewportHeight: number): number {
	if (viewportHeight <= 0) return 0;

	const remaining = scrollHeight - viewportHeight - scrollTop;
	return Math.min(1, Math.max(0, 1 - remaining / (viewportHeight / 2)));
}

/** Moves `scrollTop` toward `maxScrollTop` by `endProgress` (0-1); never moves it backwards. */
export function easeTowardScrollEnd(scrollTop: number, maxScrollTop: number, endProgress: number): number {
	if (endProgress <= 0 || maxScrollTop <= scrollTop) return scrollTop;
	return scrollTop + (maxScrollTop - scrollTop) * endProgress;
}
