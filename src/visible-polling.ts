/** Poll visual state only while the webview is visible. Remote-control polling remains separate. */
export function startVisiblePolling(callback: () => void, intervalMs: number): () => void {
  let timer: ReturnType<typeof setInterval> | undefined;
  function update(): void {
    if (timer !== undefined) clearInterval(timer);
    timer = undefined;
    if (document.hidden) return;
    callback();
    timer = setInterval(callback, intervalMs);
  }
  document.addEventListener('visibilitychange', update);
  update();
  return () => {
    document.removeEventListener('visibilitychange', update);
    if (timer !== undefined) clearInterval(timer);
  };
}
