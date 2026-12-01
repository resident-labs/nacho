export const DRAWER_BREAKPOINT = 768;
export const SPLIT_BREAKPOINT = 640;
export const GRID_MIN_CELL = 160;
export const LONG_PRESS_MS = 500;
const LONG_PRESS_SLOP = 10;
const SWIPE_DISTANCE = 56;

/**
 * @typedef {{ width: number, height: number, coarse: boolean, mac: boolean }} Viewport
 */

/**
 * @param {Window} win
 * @returns {Viewport}
 */
export function readViewport(win) {
  return {
    width: win.innerWidth,
    height: win.visualViewport ? win.visualViewport.height : win.innerHeight,
    coarse: win.matchMedia("(pointer: coarse)").matches,
    mac: /Mac|iPhone|iPad|iPod/.test(win.navigator.platform || win.navigator.userAgent),
  };
}

/**
 * @param {Window} win
 * @param {(viewport: Viewport) => void} onChange
 * @returns {() => void}
 */
export function trackViewport(win, onChange) {
  const root = win.document.documentElement;
  let frame = 0;
  let lastWidth = -1;
  let lastCoarse = false;
  const apply = () => {
    frame = 0;
    const vv = win.visualViewport;
    const height = vv ? vv.height : win.innerHeight;
    const offset = vv ? vv.offsetTop : 0;
    root.style.setProperty("--n-vvh", `${Math.round(height)}px`);
    root.style.setProperty("--n-vv-top", `${Math.round(offset)}px`);
    root.style.setProperty("--n-keyboard", `${Math.max(0, Math.round(win.innerHeight - height - offset))}px`);
    const viewport = readViewport(win);
    if (viewport.width !== lastWidth || viewport.coarse !== lastCoarse) {
      lastWidth = viewport.width;
      lastCoarse = viewport.coarse;
      onChange(viewport);
    }
  };
  const schedule = () => {
    if (frame === 0) frame = win.requestAnimationFrame(apply);
  };
  win.addEventListener("resize", schedule);
  win.visualViewport?.addEventListener("resize", schedule);
  win.visualViewport?.addEventListener("scroll", schedule);
  apply();
  return () => {
    win.removeEventListener("resize", schedule);
    win.visualViewport?.removeEventListener("resize", schedule);
    win.visualViewport?.removeEventListener("scroll", schedule);
  };
}

/**
 * @typedef {{ timer: ReturnType<typeof setTimeout> | null, x: number, y: number, fired: boolean }} PressState
 */

/** @type {WeakMap<EventTarget, PressState>} */
const presses = new WeakMap();

/**
 * @param {(x: number, y: number) => void} onLongPress
 * @returns {Record<string, (event: PointerEvent) => void>}
 */
export function longPressHandlers(onLongPress) {
  /** @param {PointerEvent} event */
  const cancel = (event) => {
    const state = event.currentTarget ? presses.get(event.currentTarget) : undefined;
    if (state?.timer) {
      clearTimeout(state.timer);
      state.timer = null;
    }
  };
  return {
    pointerdown: (event) => {
      const target = event.currentTarget;
      if (event.pointerType !== "touch" || !target) return;
      /** @type {PressState} */
      const state = { timer: null, x: event.clientX, y: event.clientY, fired: false };
      state.timer = setTimeout(() => {
        state.timer = null;
        state.fired = true;
        if (typeof navigator !== "undefined" && "vibrate" in navigator) navigator.vibrate(8);
        onLongPress(state.x, state.y);
      }, LONG_PRESS_MS);
      presses.set(target, state);
    },
    pointermove: (event) => {
      const state = event.currentTarget ? presses.get(event.currentTarget) : undefined;
      if (state?.timer && Math.hypot(event.clientX - state.x, event.clientY - state.y) > LONG_PRESS_SLOP) cancel(event);
    },
    pointerup: cancel,
    pointercancel: cancel,
    pointerleave: cancel,
  };
}

/**
 * @param {EventTarget | null} target
 * @returns {boolean}
 */
export function consumeLongPress(target) {
  const state = target ? presses.get(target) : undefined;
  if (!state?.fired || !target) return false;
  presses.delete(target);
  return true;
}

/**
 * @typedef {{ x: number, y: number, id: number }} SwipeStart
 */

/**
 * @param {"left" | "right" | "down"} direction
 * @param {() => void} onSwipe
 * @returns {Record<string, (event: PointerEvent) => void>}
 */
export function swipeHandlers(direction, onSwipe) {
  /** @type {WeakMap<EventTarget, SwipeStart>} */
  const swipes = new WeakMap();
  return {
    pointerdown: (event) => {
      if (event.pointerType === "mouse" || !event.currentTarget) return;
      swipes.set(event.currentTarget, { x: event.clientX, y: event.clientY, id: event.pointerId });
    },
    pointerup: (event) => {
      const start = event.currentTarget ? swipes.get(event.currentTarget) : undefined;
      if (!start || start.id !== event.pointerId || !event.currentTarget) return;
      swipes.delete(event.currentTarget);
      const dx = event.clientX - start.x;
      const dy = event.clientY - start.y;
      const horizontal = Math.abs(dx) > Math.abs(dy) * 1.4;
      if (direction === "left" && horizontal && dx < -SWIPE_DISTANCE) onSwipe();
      else if (direction === "right" && horizontal && dx > SWIPE_DISTANCE) onSwipe();
      else if (direction === "down" && !horizontal && dy > SWIPE_DISTANCE) onSwipe();
    },
    pointercancel: (event) => {
      if (event.currentTarget) swipes.delete(event.currentTarget);
    },
  };
}
