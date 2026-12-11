import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { appState } from '../src/js/core/state.js';
import { initToastsLocker, nexusAbort, nexusIsMode } from '../src/js/features/toasts-locker/index.js';

type Listener = (ev: { payload?: unknown }) => void;

function makeFakeElement() {
  const classes = new Set<string>();
  return {
    textContent: '',
    innerHTML: '',
    style: { setProperty: () => {} },
    firstElementChild: null as unknown,
    classList: {
      add: (...xs: string[]) => xs.forEach((x) => classes.add(x)),
      remove: (...xs: string[]) => xs.forEach((x) => classes.delete(x)),
      contains: (x: string) => classes.has(x),
      toggle: (x: string, force?: boolean) => {
        const next = force !== undefined ? force : !classes.has(x);
        if (next) classes.add(x);
        else classes.delete(x);
        return next;
      },
    },
  };
}

describe('In-session Passkey / Biometric HUD and PC Lock removal', () => {
  const listeners = new Map<string, Listener>();
  let islandEl: ReturnType<typeof makeFakeElement>;
  let bioBoxEl: ReturnType<typeof makeFakeElement>;
  let glyphEl: ReturnType<typeof makeFakeElement>;
  let labelEl: ReturnType<typeof makeFakeElement>;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal('requestAnimationFrame', () => 0);
    listeners.clear();
    appState.currentView = 'view-compact';
    appState.alarmActive = false;

    islandEl = makeFakeElement();
    islandEl.classList.add('island', 'state-compact');
    bioBoxEl = makeFakeElement();
    bioBoxEl.classList.add('c-biometric-hud', 'hidden');
    glyphEl = makeFakeElement();
    labelEl = makeFakeElement();

    const byId: Record<string, unknown> = {
      island: islandEl,
      'c-biometric-box': bioBoxEl,
      'bio-glyph-wrap': glyphEl,
      'bio-label': labelEl,
    };
    vi.spyOn(document, 'getElementById').mockImplementation((id: string) => (byId[id] ?? null) as HTMLElement | null);

    localStorage.setItem('inex.settings.v1', JSON.stringify({ general: { lockToast: true } }));

    (window as unknown as { __TAURI__?: unknown }).__TAURI__ = {
      core: { invoke: vi.fn().mockResolvedValue(undefined) },
      event: {
        listen: vi.fn((name: string, fn: Listener) => {
          listeners.set(name, fn);
          return Promise.resolve(() => listeners.delete(name));
        }),
      },
    };

    initToastsLocker();
  });

  afterEach(async () => {
    nexusAbort();
    await Promise.resolve();
    await Promise.resolve();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.useRealTimers();
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  });

  it('does not register session-lock-changed for PC Lock/Sleep unlock animations', () => {
    expect(listeners.has('session-lock-changed')).toBe(false);
    expect(listeners.has('native-prompt-changed')).toBe(true);
    expect(listeners.has('native-auth-result')).toBe(true);
  });

  it('keeps scanning beyond 8s while prompt is open and flashes Cross repeatedly on biometric failures', () => {
    listeners.get('native-prompt-changed')?.({ payload: { active: true } });
    vi.advanceTimersByTime(150);
    expect(nexusIsMode('lockwait')).toBe(true);
    expect(labelEl.textContent).toBe('Locked');

    // Previously cut off at 8000ms; must stay scanning past 15s while Passkey/Hello is active
    vi.advanceTimersByTime(15000);
    expect(nexusIsMode('lockwait')).toBe(true);

    // Wrong finger attempt #1 -> red Cross ("Retry") -> returns to scanning ("Locked")
    listeners.get('native-auth-result')?.({ payload: { kind: 'bio', outcome: 'fail' } });
    expect(nexusIsMode('fail')).toBe(true);
    expect(labelEl.textContent).toBe('Retry');
    vi.advanceTimersByTime(950);
    expect(nexusIsMode('lockwait')).toBe(true);

    // Wrong finger attempt #2 -> red Cross again
    listeners.get('native-auth-result')?.({ payload: { kind: 'bio', outcome: 'fail' } });
    expect(nexusIsMode('fail')).toBe(true);
    vi.advanceTimersByTime(950);
    expect(nexusIsMode('lockwait')).toBe(true);

    // Successful verification -> Done check and exits cleanly after hold timer
    listeners.get('native-auth-result')?.({ payload: { kind: 'bio', outcome: 'ok' } });
    expect(nexusIsMode('done')).toBe(true);
    expect(labelEl.textContent).toBe('Done');
    vi.advanceTimersByTime(2300);
    expect(islandEl.classList.contains('biometric-active')).toBe(false);
  });

  it('shows red Cross when a WebAuthN passkey prompt is canceled instead of fake green Done', () => {
    listeners.get('native-auth-result')?.({ payload: { kind: 'webauthn', outcome: 'start' } });
    vi.advanceTimersByTime(150);
    expect(nexusIsMode('lockwait')).toBe(true);

    listeners.get('native-auth-result')?.({ payload: { kind: 'webauthn', outcome: 'cancel' } });
    expect(nexusIsMode('fail')).toBe(true);
    expect(labelEl.textContent).toBe('Cancelled');
  });
});
