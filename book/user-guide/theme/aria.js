// Live copies of the Mac app's status pill, search bar, menu bar, and Settings
// window, for the guide's pages. Their sizes, tints, and labels come from the
// Swift source under clients/Aria and clients/Shared/Brand, so update both
// together. The glyphs and the scenes around them are drawn here.
//
//   <aria-pill state="recording" names="loading" clock="0"></aria-pill>
//   <aria-pill-run script="dictation"></aria-pill-run>
//   <aria-window view="home"></aria-window>
(() => {
  "use strict";

  const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");

  // OverlayStyle.swift
  const TINT = {
    recording: "rgb(224 107 115)",
    ink: "#ecebe7",
    working: "rgb(230 191 122)",
    done: "rgb(150 240 215)",
    quiet: "rgb(184 184 184)",
    names: "rgb(143 179 230)",
  };

  // ---------------------------------------------------------------- ribbon
  // A port of clients/Shared/Brand/RibbonMotion.swift.
  const R = {
    width: 26, middle: 6, spread: 3.2, maxHeight: 3.4, periods: 1.5,
    phaseGap: 0.9, segments: 28, lineWidth: 1.6,
    attack: 0.015, release: 0.12, stiffness: 550, dampingRatio: 0.72, heightCap: 1.08,
    breathFloor: 0.06, breathSwing: 0.06, breathPeriod: 4, baseSpeed: 3.2, energySpeed: 3.2,
    simStep: 1 / 240, maxFrameGap: 0.1,
    sweepPeriod: 1.05, sweepSoftness: 0.18, sweepHeight: 0.8, sweepEnergy: 0.6, handOff: 0.35,
    sweepRegrow: 0.25,
  };
  const clamp = (v, lo, hi) => Math.min(Math.max(v, lo), hi);
  const smoothstep = (a, b, x) => { const k = clamp((x - a) / (b - a), 0, 1); return k * k * (3 - 2 * k); };
  const mix = (a, b, k) => a + (b - a) * k;

  class RibbonMotion {
    constructor() { this.level = 0; this.height = 0; this.velocity = 0; this.phase = 0; this.clock = 0; this.handOffHeight = 0; this.sweptFor = null; }
    static breath(t) { return R.breathFloor + R.breathSwing * (0.5 + 0.5 * Math.sin((2 * Math.PI * t) / R.breathPeriod)); }
    listen(input, dt) {
      this.sweptFor = null;
      let remaining = clamp(dt, 0, R.maxFrameGap);
      const damping = 2 * R.dampingRatio * Math.sqrt(R.stiffness);
      while (remaining > 0) {
        const step = Math.min(R.simStep, remaining);
        const settle = input > this.level ? R.attack : R.release;
        this.level += (input - this.level) * (1 - Math.exp(-step / settle));
        const goal = Math.max(this.level, RibbonMotion.breath(this.clock));
        this.velocity += (R.stiffness * (goal - this.height) - damping * this.velocity) * step;
        this.height += this.velocity * step;
        this.phase -= (R.baseSpeed + R.energySpeed * clamp(this.height, 0, 1)) * step;
        this.clock += step;
        remaining -= step;
      }
    }
    transcribe(dt) {
      const elapsed = clamp(dt, 0, R.maxFrameGap);
      if (this.sweptFor === null) { this.handOffHeight = clamp(this.height, 0, R.heightCap); this.sweptFor = 0; }
      this.sweptFor += elapsed;
      this.phase -= (R.baseSpeed + R.energySpeed * R.sweepEnergy) * elapsed;
    }
    share(p) {
      if (this.sweptFor === null) return clamp(this.height, 0, R.heightCap);
      return mix(this.handOffHeight, RibbonMotion.sweepShare(p, this.sweptFor), smoothstep(0, R.handOff, this.sweptFor));
    }
    static sweepShare(p, elapsed) {
      const s = R.sweepSoftness;
      const lap = (elapsed / R.sweepPeriod) % 1;
      const edge = lap * (1 + 2 * s) - s;
      return R.sweepHeight * smoothstep(0, R.sweepRegrow, lap) * smoothstep(edge - s, edge + s, p);
    }
    outline() {
      const pts = [0, 1].map((i) => {
        const baseline = R.middle + (i === 0 ? -1 : 1) * (R.spread / 2);
        const out = [];
        for (let k = 0; k <= R.segments; k++) {
          const p = k / R.segments;
          const wave = Math.sin(2 * Math.PI * R.periods * p + this.phase + i * R.phaseGap);
          out.push([R.width * p, baseline - R.maxHeight * this.share(p) * Math.sin(Math.PI * p) * wave]);
        }
        return out;
      });
      return pts[0].concat(pts[1].reverse());
    }
  }

  // A made-up voice: syllables at about 4 per second, in phrases with pauses.
  function speech(t) {
    const inPhrase = t % 3.1 < 2.3 ? 1 : 0;
    const syllable = Math.max(0, Math.sin(t * 2 * Math.PI * 4.2)) ** 2;
    return inPhrase * syllable * (0.5 + 0.5 * Math.abs(Math.sin(t * 1.9 + 0.7))) * 0.9;
  }

  // ---------------------------------------------------------------- glyphs
  // Stand-ins for the SF Symbols the app names, on a 12 pt grid.
  const S = 'fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"';
  const GLYPH = {
    checkmark: `<path ${S} d="M2.6 6.4 5 8.8l4.5-5.4"/>`,
    xmark: `<path ${S} d="M3.2 3.2l5.6 5.6M8.8 3.2 3.2 8.8"/>`,
    silence: `<g fill="currentColor"><circle cx="1" cy="6" r="1"/><rect x="3" y="5" width="6" height="2" rx="1"/><circle cx="11" cy="6" r="1"/></g>`,
    bubble: `<path ${S} d="M3 1.5h6a2 2 0 0 1 2 2v4a2 2 0 0 1-2 2H5l-2.5 1.6V9.4A2 2 0 0 1 1 7.5v-4a2 2 0 0 1 2-2Z"/>`,
    exclamation: `<circle ${S} cx="6" cy="6" r="5"/><path ${S} d="M6 3.5v3M6 8.5h.01"/>`,
    undo: `<path ${S} d="M4.6 1.6 2 4.2l2.6 2.6M2 4.2h5a3 3 0 0 1 0 6H4"/>`,
    alignLeft: `<path ${S} d="M1.8 2.1h8.4M1.8 4.7h5.6M1.8 7.3h8.4M1.8 9.9h5.6"/>`,
    clipboard: `<rect ${S} x="2.2" y="3.4" width="5.6" height="7" rx="1"/><path ${S} d="M4.6 1.6h4.2a1 1 0 0 1 1 1v5.8"/>`,
    history: `<path ${S} d="M2.4 6a3.8 3.8 0 1 0 1.1-2.7"/><path ${S} d="M2.2 1.9v1.8H4M6 4v2.2l1.5 1"/>`,
    notTyped: `<path ${S} d="M1.8 3h6M1.8 6h3.6M1.8 9h2.4M7.4 7.2l3 3M10.4 7.2l-3 3"/>`,
    hand: `<path ${S} d="M4 6.2V2.6a.8.8 0 0 1 1.6 0v3M5.6 5.4V1.9a.8.8 0 0 1 1.6 0v3.5M7.2 5V2.6a.8.8 0 0 1 1.6 0v4.6c0 2-1.3 3.4-3.2 3.4-1.4 0-2.2-.7-2.9-1.9L1.6 6.6a.8.8 0 0 1 1.3-.9L4 7"/>`,
    nosign: `<circle ${S} cx="6" cy="6" r="4.4"/><path ${S} d="M2.9 9.1l6.2-6.2"/>`,
    ibeam: `<path ${S} d="M4.2 1.8c1 0 1.8.4 1.8 1.2v6c0 .8.8 1.2 1.8 1.2M7.8 1.8C6.8 1.8 6 2.2 6 3M4.2 10.2c1 0 1.8-.4 1.8-1.2M4.6 6h2.8"/>`,
    return: `<path ${S} d="M9.8 2.4v3.4a1.6 1.6 0 0 1-1.6 1.6H2.4M4.6 5.2 2.4 7.4l2.2 2.2"/>`,
    sparkles: `<path fill="currentColor" d="M5 1.2l1 2.8 2.8 1-2.8 1L5 8.8 4 6 1.2 5 4 4zM9.4 7.2l.5 1.4 1.4.5-1.4.5-.5 1.4-.5-1.4-1.4-.5 1.4-.5z"/>`,
    iphone: `<rect ${S} x="3.4" y="1.2" width="5.2" height="9.6" rx="1.3"/>`,
    applewatch: `<rect ${S} x="3" y="2.8" width="6" height="6.4" rx="1.6"/><path ${S} d="M4.4 2.8V1.2h3.2v1.6M4.4 9.2v1.6h3.2V9.2"/>`,
  };
  const glyph = (name, tint) =>
    `<svg class="glyph" viewBox="0 0 12 12" style="color:${tint}" aria-hidden="true">${GLYPH[name]}</svg>`;

  // Icons on a 16 pt grid.
  const P = 'fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"';
  const ICON = {
    mac: `<rect ${P} x="1.4" y="2.5" width="13.2" height="9" rx="1.2"/><path ${P} d="M1.4 9.5h13.2M8 11.5V14M5.8 14h4.4"/>`,
    checkmark: `<g transform="scale(1.333)">${GLYPH.checkmark}</g>`,
    alignLeft: `<g transform="scale(1.333)">${GLYPH.alignLeft}</g>`,
    sparkles: `<g transform="scale(1.333)">${GLYPH.sparkles}</g>`,
    newPrompt: `<path ${P} d="M8 3H3a1 1 0 0 0-1 1v9a1 1 0 0 0 1 1h9a1 1 0 0 0 1-1V8M6 10l.5-2L13 1.5l1.5 1.5L8 9.5z"/>`,
    doc: `<path ${P} d="M4 1.8h5l3 3v9.4H4zM9 1.8v3h3M6 8h4M6 10.6h4"/>`,
    gear: `<circle ${P} cx="8" cy="8" r="2.2"/><path ${P} d="M8 1.8v2M8 12.2v2M1.8 8h2M12.2 8h2M3.6 3.6l1.4 1.4M11 11l1.4 1.4M3.6 12.4 5 11M11 5l1.4-1.4"/>`,
    search: `<circle ${P} cx="7" cy="7" r="4.6"/><path ${P} d="M10.4 10.4 14 14"/>`,
    send: `<path ${P} d="M8 14V2M2.5 7.5 8 2l5.5 5.5"/>`,
    chevron: `<path ${P} stroke-width="2.2" d="M3.4 6 8 10.6l4.6-4.6"/>`,
    stop: `<rect x="3" y="3" width="10" height="10" rx="2" fill="currentColor"/>`,
    mic: `<rect ${P} x="5.6" y="1.6" width="4.8" height="8" rx="2.4"/><path ${P} d="M3.4 7.6a4.6 4.6 0 0 0 9.2 0M8 12.2v2.2"/>`,
    waveform: `<path ${P} d="M2 8h.01M4.6 5.6v4.8M7.2 3v10M9.8 5v6M12.4 6.6v2.8M14.8 8h.01"/>`,
    bubble: `<path ${P} d="M2.4 3.6a1.6 1.6 0 0 1 1.6-1.6h8a1.6 1.6 0 0 1 1.6 1.6v5.6a1.6 1.6 0 0 1-1.6 1.6H6.4L3.2 13.6v-2.8a1.6 1.6 0 0 1-.8-1.4z"/>`,
    bubbles: `<path ${P} d="M1.8 3.2A1.4 1.4 0 0 1 3.2 1.8h6a1.4 1.4 0 0 1 1.4 1.4v4a1.4 1.4 0 0 1-1.4 1.4H5.4L3 10.6V8.6a1.4 1.4 0 0 1-1.2-1.4z"/><path ${P} d="M12.6 6.4h.2a1.4 1.4 0 0 1 1.4 1.4v3.6a1.4 1.4 0 0 1-1.2 1.4v2l-2.4-2H7.8a1.4 1.4 0 0 1-1.4-1.4v-.6"/>`,
    textBubble: `<path ${P} d="M2.4 3.6a1.6 1.6 0 0 1 1.6-1.6h8a1.6 1.6 0 0 1 1.6 1.6v5.6a1.6 1.6 0 0 1-1.6 1.6H6.4L3.2 13.6v-2.8a1.6 1.6 0 0 1-.8-1.4z"/><path ${P} d="M5.2 5.2h5.6M5.2 7.6h3.6"/>`,
  };
  const icon = (name) => `<svg class="icon" viewBox="0 0 16 16" aria-hidden="true">${ICON[name] ?? PANE_ICON[name]}</svg>`;

  // ---------------------------------------------------------------- ground
  // The pictures stay dark in every theme, so none glares on a dark page.
  // The plain color at the end tells brightBehind that the ground is dark.
  const GROUND = `background: radial-gradient(42% 26% at 72% 68%, rgba(150,240,215,.2), transparent), radial-gradient(90% 34% at 60% 70%, rgba(150,240,215,.1), transparent),
    linear-gradient(#0c0e10, #10171a 66%, #090b0c 78%) #0c0e10;
    box-shadow: inset 0 0 0 1px rgba(236,235,231,.08);`;
  const LIGHTS = '<div class="lights"><i></i><i></i><i></i></div>';
  const LIGHTS_CSS = `.lights i { border-radius: 50%; background: #ec6765; } .lights i:nth-child(2) { background: #f5cc45; } .lights i:nth-child(3) { background: #65c466; }`;

  // ---------------------------------------------------------------- clock
  // One timer drives every component on the page, and only those on screen.
  const live = new Set();
  let last = 0;
  let running = false;
  function frame(now) {
    if (!live.size) { running = false; last = 0; return; }
    const dt = last ? Math.min(0.1, (now - last) / 1000) : 0;
    last = now;
    for (const c of live) c.tick(dt);
    requestAnimationFrame(frame);
  }
  const seen = new IntersectionObserver((entries) => {
    for (const e of entries) e.isIntersecting ? live.add(e.target) : live.delete(e.target);
    if (live.size && !running) { running = true; requestAnimationFrame(frame); }
  });

  const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
  // GlassLook.swift: the app reads how bright the windows behind the pill
  // are. Here the nearest painted background stands in for them.
  function brightBehind(el) {
    for (let n = el; n; n = n.parentElement || n.getRootNode().host) {
      const [r, g, b, a = 1] = (getComputedStyle(n).backgroundColor.match(/[\d.]+/g) || []).map(Number);
      if (a > 0) return (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255 > 0.7;
    }
    return true;
  }
  const timer = (s) => `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, "0")}`;

  // ---------------------------------------------------------------- pill
  // PillState.swift: each state's tint and words. StatusPillView.swift: its mark.
  const words = (n) => (n === 1 ? "1 word" : `${n} words`);
  const STATES = {
    recording: { tint: TINT.recording, mark: "ribbon", detail: () => null },
    transcribing: { tint: TINT.working, mark: "ribbon", detail: () => "transcribing" },
    typing: { tint: TINT.working, mark: "sweep", detail: () => "typing" },
    done: { tint: TINT.done, mark: "checkmark", detail: (a) => words(a.words) },
    copied: { tint: TINT.done, mark: "clipboard", detail: (a) => `copied · ${words(a.words)}` },
    history: { tint: TINT.quiet, mark: "history", detail: (a) => `saved to history · ${words(a.words)}` },
    "not-typed": { tint: TINT.quiet, mark: "notTyped", detail: (a) => `not typed · ${words(a.words)}` },
    canceled: { tint: TINT.quiet, mark: "xmark", detail: () => "canceled" },
    undone: { tint: TINT.done, mark: "undo", detail: () => "undone" },
    "undo-refused": { tint: TINT.quiet, mark: "alignLeft", detail: () => "undo unavailable" },
    interrupted: { tint: TINT.quiet, mark: "hand", detail: () => "stopped · focus moved" },
    excluded: { tint: TINT.quiet, mark: "nosign", detail: (a) => `off in ${a.appName || "this app"}` },
    "no-field": { tint: TINT.quiet, mark: "ibeam", detail: () => "no text field" },
    "return-dropped": { tint: TINT.quiet, mark: "return", detail: (a) => `${words(a.words)} · return not sent` },
    asking: { tint: TINT.working, mark: "sparkles", detail: (a) => a.step || "thinking" },
    replied: { tint: TINT.done, mark: "checkmark", detail: () => "replied" },
    // Calls/CallSurface.swift
    "call-offer": { tint: TINT.recording, mark: "dot", detail: () => "Zoom call", ends: [["Transcribe", "chevron"]] },
    call: { tint: TINT.recording, mark: "ribbon", detail: () => null, ends: ["stop"] },
    "call-finishing": { tint: TINT.working, mark: "ribbon", detail: () => "transcribing", ends: [] },
    "call-writing": { tint: TINT.working, mark: "ribbon", detail: () => "Claude · writing", ends: ["stop"] },
    "call-ready": { tint: TINT.done, mark: "checkmark", detail: () => "note ready", ends: ["Open"] },
    "call-empty": { tint: TINT.quiet, mark: "silence", detail: () => "no transcript text", ends: [] },
    "no-speech": { tint: TINT.quiet, mark: "silence", detail: () => "no speech" },
    "no-reply": { tint: TINT.quiet, mark: "bubble", detail: () => "no reply" },
    failed: { tint: TINT.ink, mark: "exclamation", detail: (a) => a.message || "couldn't type" },
  };
  const TIMED = new Set(["recording", "asking", "call"]);
  const LISTENING = new Set(["recording", "call"]);
  const WORKING = new Set(["transcribing", "call-finishing", "call-writing"]);

  const PILL_CSS = `
    :host { display: inline-block; zoom: var(--pill-zoom, 1.4); vertical-align: middle; line-height: 0; }
    /* GlassUnderView.swift. The app also bends what's behind at the rim, which CSS can't. */
    .pill { position: relative; display: inline-flex; align-items: center; gap: 7px; height: 30px; box-sizing: border-box;
      padding: 9px; border-radius: 15px; background: rgba(6,8,12,.10); overflow: hidden; isolation: isolate;
      box-shadow: 0 10px 26px -12px rgba(0,0,0,.55), 0 2px 6px -2px rgba(0,0,0,.25);
      font: 500 12px/1 -apple-system, BlinkMacSystemFont, "SF Pro Text", system-ui, sans-serif;
      font-variant-numeric: tabular-nums; color: ${TINT.ink}; -webkit-font-smoothing: antialiased;
      transition: opacity .3s ease; }
    .pill.app { padding: 5px 9px 5px 5px; }
    .lens, .core { position: absolute; inset: 0; z-index: 0; border-radius: inherit; pointer-events: none; }
    .lens { -webkit-backdrop-filter: blur(.8px) saturate(1.3); backdrop-filter: blur(.8px) saturate(1.3); }
    .core { -webkit-backdrop-filter: blur(6px) brightness(.6) saturate(1.4); backdrop-filter: blur(6px) brightness(.6) saturate(1.4);
      -webkit-mask: linear-gradient(transparent 1.8px, #000 8.4px calc(100% - 8.4px), transparent calc(100% - 1.8px)),
        linear-gradient(to right, transparent 1.8px, #000 8.4px calc(100% - 8.4px), transparent calc(100% - 1.8px));
      -webkit-mask-composite: source-in; mask-composite: intersect; }
    .pill::before { content: ""; position: absolute; inset: 0; z-index: 2; pointer-events: none;
      background: radial-gradient(120% 75% at 50% -25%, rgba(255,255,255,.2), transparent 62%),
        radial-gradient(65% 60% at 50% 128%, rgba(255,255,255,.14), transparent 70%); }
    .pill::after { content: ""; position: absolute; inset: 0; z-index: 3; border-radius: inherit; padding: 1.2px; pointer-events: none;
      background: radial-gradient(64px 32px at 10px 0, rgba(255,255,255,.95), transparent 70%),
        radial-gradient(64px 32px at calc(100% - 10px) 100%, rgba(255,255,255,.55), transparent 70%),
        linear-gradient(rgba(255,255,255,.42), rgba(255,255,255,.08) 50%, rgba(255,255,255,.24));
      -webkit-mask: linear-gradient(#000 0 0) content-box, linear-gradient(#000 0 0); -webkit-mask-composite: xor; mask-composite: exclude; }
    .label { text-shadow: 0 1px 2px rgba(0,0,0,.55), 0 0 10px rgba(0,0,0,.3); }
    /* GlassStyle.swift: the bright look. */
    .pill.bright { color: rgba(0,0,0,.85); background: rgba(255,255,255,.22);
      box-shadow: 0 10px 26px -12px rgba(0,0,0,.35), 0 2px 6px -2px rgba(0,0,0,.18); }
    .pill.bright .core { -webkit-backdrop-filter: blur(6px) brightness(1.15) saturate(1.4); backdrop-filter: blur(6px) brightness(1.15) saturate(1.4); }
    .pill.bright::after { background: radial-gradient(64px 32px at 10px 0, #fff, transparent 70%),
      linear-gradient(rgba(255,255,255,.7), rgba(255,255,255,.2) 50%, rgba(0,0,0,.14)); }
    .pill.bright .label { text-shadow: 0 0 8px rgba(255,255,255,.6); }
    .pill.bright .label .dim { color: rgba(0,0,0,.45); }
    .pill.bright .mark > :not(.appicon), .pill.bright .rim { filter: brightness(.7) saturate(1.6); }
    .floor { position: absolute; inset: 0; z-index: 0; pointer-events: none; }
    .glow { position: absolute; inset: 0; opacity: 0; transform-origin: 50% 100%;
      background: radial-gradient(ellipse 62% 76% at 50% 100%, color-mix(in srgb, ${TINT.done} 30%, transparent), transparent); }
    .glow.lit { animation: rise 2.6s forwards; }
    @keyframes rise { 0% { opacity: 0; transform: scaleY(0); } 23% { opacity: 1; filter: brightness(1.35); transform: scaleY(1.15); } 100% { opacity: 1; filter: none; transform: scaleY(1); } }
    .rim { position: absolute; inset: 0; overflow: visible; }
    /* OverlayStyle.swift: the vocabulary line and its halo. */
    .rim path { fill: none; stroke: ${TINT.names}; stroke-width: 1.5; stroke-linecap: round; stroke-dasharray: 1 1;
      filter: drop-shadow(0 0 2px color-mix(in srgb, ${TINT.names} 80%, transparent)); }
    .mark, .label { position: relative; z-index: 1; display: inline-flex; align-items: center; }
    .mark { gap: 6px; height: 12px; }
    .pill.app .mark { height: 20px; }
    .label { gap: 4px; padding-right: 4px; white-space: nowrap; }
    .label .dim { color: rgba(236,235,231,.5); }
    /* CallMetrics.swift and CallStatusView.swift: the call pill and its quiet buttons. */
    .pill:has(.button) { padding: 0 6px 0 13px; }
    .pill:has(.button):has(canvas) { padding-left: 9px; }
    .pill:has(.button) .label { padding-right: 2px; }
    .button { position: relative; z-index: 1; display: flex; align-items: center; justify-content: center; box-sizing: border-box; min-width: 18px; height: 18px;
      border-radius: 9px; font-size: 11px; background: color-mix(in srgb, currentColor 13%, transparent); }
    .button.named { padding: 0 8px; }
    .button.split { padding: 0 7px 0 8px; }
    .button.split i { width: .75px; height: 10px; margin: 0 5px 0 6px; background: color-mix(in srgb, currentColor 24%, transparent); }
    .button .icon { width: 10px; height: 10px; }
    .button.split .icon { width: 7px; height: 7px; }
    .dot { width: 6px; height: 6px; border-radius: 50%; background: currentColor; }
    canvas { width: 38px; height: 24px; margin: -6px; }
    .glyph { width: 12px; height: 12px; }
    .breathe { animation: breathe 1.4s ease-in-out infinite alternate; }
    @keyframes breathe { to { transform: scale(1.25); } }
    .sweep { width: ${R.width}px; height: 1.5px; border-radius: 1px; overflow: hidden;
      background: color-mix(in srgb, currentColor 30%, transparent); }
    .sweep::before { content: ""; display: block; height: 100%; background: linear-gradient(to right, transparent, currentColor, transparent);
      animation: sweep 1.6s linear -.8s infinite; }
    @keyframes sweep { from { transform: translateX(-100%); } to { transform: translateX(100%); } }
    :host([paused]) :is(.glow, .breathe), :host([paused]) .sweep::before { animation-play-state: paused; }
    .appicon { position: relative; width: 20px; height: 20px; }
    .appicon::before { content: ""; position: absolute; inset: calc(20px * 100 / 1024); border-radius: calc(20px * 185 / 1024);
      background: linear-gradient(#fbe27a, #f2c230 45%, #fff 46%, #f7f5ef); box-shadow: inset 0 0 0 .5px rgba(0,0,0,.25); }
    @media (prefers-reduced-motion: reduce) {
      .breathe, .glow.lit { animation: none; } .glow.lit { opacity: 1; }
      .sweep::before { animation: none; }
    }
  `;

  class AriaPill extends HTMLElement {
    static observedAttributes = ["state", "words", "step", "prompt", "app", "app-name", "device", "names", "glow", "quiet", "message", "clock"];

    constructor() {
      super();
      this.attachShadow({ mode: "open" }).innerHTML = `<style>${PILL_CSS}</style><span class="pill"></span>`;
      this.pill = this.shadowRoot.querySelector(".pill");
      this.motion = new RibbonMotion();
      this.t = 0;
    }

    connectedCallback() { this.render(); seen.observe(this); }
    disconnectedCallback() { seen.unobserve(this); live.delete(this); }
    attributeChangedCallback(name, before, after) {
      if (before === after || !this.isConnected) return;
      if (name === "state" && after === "recording") this.motion = new RibbonMotion();
      if (name === "clock") this.clockStart = this.t - Number(after || 0);
      this.render();
    }

    get attrs() {
      const a = (n) => this.getAttribute(n);
      return {
        state: a("state") || "recording", words: Number(a("words") || 8), step: a("step"), prompt: a("prompt"),
        app: a("app"), appName: a("app-name"), device: a("device"), names: a("names"),
        glow: this.hasAttribute("glow"), quiet: this.hasAttribute("quiet"), message: a("message"), clock: a("clock"),
      };
    }

    render() {
      const a = this.attrs;
      const spec = STATES[a.state] || STATES.recording;
      const ribbon = spec.mark === "ribbon";
      const showsApp = a.state === "recording" && a.app;
      let mark = "";
      if (ribbon) {
        if (showsApp) mark += `<span class="appicon" role="img" aria-label="${esc(a.appName || "app")}"></span>`;
        if (a.state === "recording" && a.device) mark += glyph(a.device, "rgba(236,235,231,.5)");
        mark += "<canvas></canvas>";
      } else if (spec.mark === "sweep") mark = `<span class="sweep" style="color:${spec.tint}"></span>`;
      else if (spec.mark === "dot") mark = `<span class="dot" style="color:${spec.tint}"></span>`;
      else mark = glyph(spec.mark, spec.tint).replace('class="glyph"', `class="glyph${a.state === "asking" ? " breathe" : ""}"`);

      const label = [a.prompt, spec.detail(a)].filter(Boolean).join(" · ");
      // StatusPillView.swift: "too quiet" takes the clock's place, which keeps counting.
      const quiet = a.quiet && a.state === "recording";
      if (TIMED.has(a.state) && a.clock !== null && this.clockStart === undefined) this.clockStart = this.t - Number(a.clock);
      const timed = TIMED.has(a.state) && a.clock !== null && !quiet;
      const tail = quiet ? `<span class="dim">too quiet</span>` : timed && `<span class="clock">${timer(this.t - this.clockStart)}</span>`;
      const text = [label && `<span>${esc(label)}</span>`, label && tail && "<span>·</span>", tail]
        .filter(Boolean).join("");

      const rim = (a.names === "loading" || a.names === "ready") && (a.state === "recording" || a.state === "transcribing");
      this.pill.className = `pill${showsApp ? " app" : ""}${brightBehind(this) ? " bright" : ""}`;
      this.pill.innerHTML =
        `<span class="lens"></span><span class="core"></span>` +
        `<span class="floor"><span class="glow${a.glow ? " lit" : ""}"></span>${rim ? `<svg class="rim"><path pathLength="1"/></svg>` : ""}</span>` +
        `<span class="mark">${mark}</span>${text ? `<span class="label">${text}</span>` : ""}` +
        (spec.ends ?? []).map((end) => {
          if (Array.isArray(end)) return `<span class="button split">${end[0]}<i></i>${icon(end[1])}</span>`;
          return ICON[end] ? `<span class="button">${icon(end)}</span>` : `<span class="button named">${end}</span>`;
        }).join("");
      this.canvas = this.pill.querySelector("canvas");
      this.clockEl = this.pill.querySelector(".clock");
      this.rimPath = this.pill.querySelector(".rim path");
      this.spec = spec;
      this.state = a.state;
      this.quiet = quiet;
      if (this.rimPath) this.drawRim(a.names);
      this.setAttribute("role", "img");
      const spoken = [label, quiet && "too quiet"].filter(Boolean).join(" · ") || a.state;
      const buttons = (spec.ends ?? []).flat().map((end) => ({ chevron: "More Choices", stop: "Stop" })[end] ?? end);
      this.setAttribute("aria-label", `${spec.ends ? "Call pill" : "Status pill"}: ${[spoken, ...buttons].join(", ")}`);
      this.paint();
    }

    // StatusPillView.swift: VocabularyRim. Loading draws to 85% over 4 s and
    // waits; ready finishes in 0.2 s and turns a step brighter.
    drawRim(names) {
      const path = this.rimPath;
      requestAnimationFrame(() => {
        const w = this.pill.offsetWidth, h = this.pill.offsetHeight, i = 1.2 + 0.75, r = h / 2 - i;
        path.setAttribute("d", `M${i} ${h / 2}A${r} ${r} 0 0 0 ${i + r} ${h - i}H${w - i - r}A${r} ${r} 0 0 0 ${w - i} ${h / 2}`);
        const ready = names === "ready";
        path.style.opacity = ready ? 1 : 0.6;
        if (reduceMotion.matches) { path.style.strokeDashoffset = 0; return; }
        path.style.transition = "none";
        path.style.strokeDashoffset = ready && this.rimWasLoading ? 0.15 : 1;
        path.getBoundingClientRect();
        path.style.transition = ready
          ? "stroke-dashoffset .2s ease-out, opacity .2s ease-out"
          : "stroke-dashoffset 4s cubic-bezier(.15,.7,.3,1)";
        path.style.strokeDashoffset = ready ? 0 : 0.15;
        this.rimWasLoading = !ready;
      });
    }

    tick(dt) {
      if (this.hasAttribute("paused")) return;
      this.t += dt;
      if (this.clockEl) this.clockEl.textContent = timer(this.t - this.clockStart);
      if (reduceMotion.matches) return;
      if (LISTENING.has(this.state)) this.motion.listen(this.quiet ? 0.2 * speech(this.t) : speech(this.t), dt);
      else if (WORKING.has(this.state)) this.motion.transcribe(dt);
      this.paint();
    }

    paint() {
      const c = this.canvas;
      if (!c) return;
      const scale = (devicePixelRatio || 1) * (parseFloat(getComputedStyle(this).zoom) || 1);
      if (c.width !== Math.round(38 * scale)) { c.width = Math.round(38 * scale); c.height = Math.round(24 * scale); }
      const g = c.getContext("2d");
      g.setTransform(scale, 0, 0, scale, 6 * scale, 6 * scale);
      g.clearRect(-6, -6, 38, 24);
      // Ribbon.swift: the wave fades to 30% while too quiet.
      g.globalAlpha = this.quiet ? 0.3 : LISTENING.has(this.state) ? 0.85 : 1;
      g.beginPath();
      this.motion.outline().forEach(([x, y], k) => (k ? g.lineTo(x, y) : g.moveTo(x, y)));
      g.closePath();
      g.fillStyle = g.strokeStyle = this.spec.tint;
      g.lineWidth = R.lineWidth;
      g.lineJoin = "round";
      g.fill();
      g.stroke();
    }
  }
  customElements.define("aria-pill", AriaPill);
  // A theme switch repaints what is behind every pill.
  new MutationObserver(() => {
    for (const pill of document.querySelectorAll("aria-pill")) pill.render();
  }).observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });

  // ---------------------------------------------------------------- scenes
  // The done and replied pills stay 1.2 s, as PillState.life keeps them. Other
  // steps are timed by hand.
  const ENTRY = "Let's merge the aria-stt fix before the release.";
  const POLISHED = "Let's merge the aria-stt fix before we cut the release.";
  const SPOKEN = ENTRY.split(" ");
  // Seconds between typed letters. The app types a batch in a fraction of a
  // second, which here would look like whole words appearing at once.
  const LETTER = 0.035;
  const SCENES = {
    search: {
      app: "Mail",
      text: POLISHED,
      steps: [
        { at: 0, caption: "In Mail, hold the Aria key and tap Command." },
        { at: 0.8, cast: [["⌥", "option"], ["⌘", "command"]], window: true, caption: "Type to find a past dictation." },
        { at: 1.8, cast: [], query: "rel" },
        { at: 2.1, cast: [["E"]], query: "rele" },
        { at: 2.4, cast: [["A"]], query: "relea" },
        { at: 2.7, cast: [["S"]], query: "releas" },
        { at: 3.0, cast: [["E"]], query: "release" },
        { at: 3.6, cast: [["⌘", "command"], ["K"]], menu: true, caption: "Press Command-K to see what you can do with it." },
        { at: 6.0, cast: [["⇥", "tab"]], menu: false, view: "prompts", caption: "Press Tab to run a prompt on it." },
        { at: 7.8, cast: [["↩", "return"]], view: "result", caption: "Press Return. The result opens here." },
        { at: 10.0, cast: [["↩", "return"]], window: false, typed: 99, caption: "Press Return again to type it into Mail." },
        { at: 13.0, end: true },
      ],
    },
    palette: {
      app: "Notes",
      hideApp: true,
      steps: [
        { at: 0, caption: "In any app, hold the Aria key and tap Command." },
        { at: 0.8, key: "opt+cmd", window: true, caption: "Click the microphone in the search field." },
        { at: 2.6, windowStep: "recording", pill: { state: "recording", clock: "0" }, caption: "Say “release.” Pause or click the square to stop." },
        { at: 4.6, windowStep: "", query: "release", pill: null, caption: "Aria searches without sending a message." },
        { at: 7.6, window: false, caption: "Press Esc to close the search bar." },
        { at: 9.0, end: true },
      ],
    },
    dictation: {
      app: "Notes",
      steps: [
        { at: 0, caption: "Click where the text goes, then tap the Aria key." },
        { at: 0.7, key: "opt", pill: { state: "recording", names: "loading", clock: "0" }, caption: "Speak. The lower rim fills while Aria loads your project's names." },
        { at: 1.5, pill: { names: "ready" } },
        { at: 1.6, heard: 1, caption: "Faint words are heard, not typed yet." },
        { at: 1.82, heard: 2 },
        { at: 2.04, heard: 3 },
        { at: 2.26, heard: 4, typed: 3, caption: "Aria types each part as you finish saying it." },
        { at: 2.48, heard: 5 },
        { at: 2.7, heard: 6 },
        { at: 2.92, heard: 7, typed: 6 },
        { at: 3.14, heard: 8 },
        { at: 3.6, key: "opt", pill: { state: "transcribing" }, caption: "Tap the Aria key again to stop." },
        { at: 4.0, typed: 8, pill: { state: "typing" } },
        { at: 4.6, pill: { state: "done", words: "8" }, caption: "Done: 8 words typed." },
        { at: 5.8, pill: null },
        { at: 7.1, end: true },
      ],
    },
    ask: {
      app: "Notes",
      steps: [
        { at: 0, caption: "Hold the Aria key and tap Shift to ask your assistant." },
        { at: 0.8, key: "opt+shift", pill: { state: "recording", glow: "", clock: "0" }, caption: "Ask your question. A mint glow marks Aria's own work." },
        { at: 3.2, key: "opt", pill: { state: "transcribing", glow: "" }, caption: "Tap the Aria key to send." },
        { at: 3.8, window: true, view: "chat", windowStep: "Thinking…", pill: { state: "asking", step: "thinking", glow: "", clock: "0" }, caption: "The chat opens in the search bar." },
        { at: 5.4, windowStep: "Reading…", pill: { state: "asking", step: "reading", glow: "", clock: "1" }, caption: "Each step your assistant takes shows as it works." },
        { at: 7.0, windowStep: "", pill: { state: "replied" }, caption: "The reply arrives under your question." },
        { at: 8.2, pill: null },
        { at: 9.6, window: false, caption: "Press Esc to close the search bar." },
        { at: 11.0, end: true },
      ],
    },
    prompt: {
      app: "Mail",
      steps: [
        { at: 0, caption: "Press a prompt's shortcut and speak." },
        { at: 0.8, cast: [["⌃", "control"], ["⌥", "option"], ["P"]], pill: { state: "recording", prompt: "Polish", clock: "0" }, caption: "The prompt's name leads the pill." },
        { at: 3.4, cast: [["⌥", "option"]], pill: { state: "transcribing", prompt: "Polish" }, caption: "Tap the Aria key to stop." },
        { at: 4.0, cast: [], pill: { state: "asking", prompt: "Polish", step: "thinking", clock: "0" }, caption: "Your assistant rewrites it. Prompts don't glow." },
        { at: 5.6, typed: 8, pill: { state: "typing", prompt: "Polish" }, caption: "The result types where you were." },
        { at: 7.4, pill: { state: "done", prompt: "Polish", words: "8" } },
        { at: 8.6, pill: null },
        { at: 10.0, end: true },
      ],
    },
  };

  const SCENE_CSS = `
    :host { display: block; margin: 1.6em 0; container-type: inline-size; }
    .scene { position: relative; border-radius: 14px; overflow: hidden; ${GROUND}
      padding: 12px 26px 24px; aspect-ratio: 4 / 3; display: flex; flex-direction: column; box-sizing: border-box; font: 13px/1.45 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; }
    .main { position: relative; flex: 1 1 auto; min-height: 0; display: flex; flex-direction: column; align-items: center; justify-content: center; }
    .palette { position: absolute; left: 50%; top: 0; width: 760px; transform: translateX(-50%) scale(calc(var(--k, .7) * .97)); transform-origin: top center;
      opacity: 0; transition: opacity .25s, transform .25s; pointer-events: none; }
    .palette.on { opacity: 1; transform: translateX(-50%) scale(var(--k, .7)); }
    .tall .window { display: none; }
    .covered .window { opacity: 0; }
    .cast { grid-column: 3; justify-self: end; align-self: end; display: flex; gap: 6px; min-height: 44px; margin-bottom: -4px; }
    .kc { box-sizing: border-box; display: flex; flex-direction: column; justify-content: space-between; min-width: 44px; height: 44px; padding: 5px 6px;
      border-radius: 7px; font-size: 9px; line-height: 1; white-space: nowrap; color: rgba(236,235,231,.6); background: rgba(236,235,231,.09);
      box-shadow: inset 0 -1px 0 rgba(0,0,0,.4), inset 0 0 0 .5px rgba(236,235,231,.12); transition: transform .35s, background .35s, color .35s, box-shadow .35s; }
    .kc b { font-size: 15.5px; font-weight: 500; }
    .kc b.solo { margin: auto; font-size: 16.5px; }
    .kc.down, .cast .kc { color: #4986d4; background: rgba(73,134,212,.15); box-shadow: inset 0 0 0 1.5px #4986d4; }
    .kc.down { background: rgba(73,134,212,.28); transform: scale(.96); transition-duration: .15s; }
    .cast .kc { animation: kc .3s ease-out; }
    @keyframes kc { from { transform: scale(.9); opacity: .4; } }
    @media (prefers-reduced-motion: reduce) { .kc { animation: none; } }
    /* The controls are smaller than in the real Notes and Mail, so the typed text stands out. */
    .window { --second: rgba(255,255,255,.55); --hair: rgba(255,255,255,.12); position: relative; width: 88%; height: 76%; display: flex; flex-direction: column; box-sizing: border-box;
      border-radius: 12px; color: rgba(255,255,255,.85); background: #1e1e1e; overflow: hidden; transition: opacity .25s;
      box-shadow: inset 0 0 0 .5px rgba(255,255,255,.14), 0 0 0 .5px rgba(0,0,0,.8), 0 22px 60px rgba(0,0,0,.55); }
    .lights { position: absolute; left: 14px; top: 14px; display: flex; gap: 6px; }
    .lights i { width: 10px; height: 10px; }
    ${LIGHTS_CSS}
    /* Buttons that don't fit wrap below the edge, out of sight. */
    .toolbar { flex: none; box-sizing: border-box; display: flex; flex-wrap: wrap; justify-content: space-between; gap: 16px 8px; height: 38px; padding: 7px 7px 0 68px; overflow: hidden; }
    .capsule { flex: none; display: flex; height: 24px; border-radius: 12px; color: var(--second); background: rgba(255,255,255,.06); }
    .capsule svg { width: 14px; height: 14px; padding: 5px; fill: none; stroke: currentColor; stroke-width: 1.35; stroke-linecap: round; stroke-linejoin: round; }
    .capsule text { fill: currentColor; stroke: none; font-size: 15.5px; }
    .capsule .dots { stroke-width: 2.4; }
    .capsule.send { background: #0091ff; color: #fff; }
    /* Reversed, so Send is the last button to wrap out of sight. */
    .Mail .toolbar { flex-direction: row-reverse; border-bottom: 1px solid var(--hair); }
    .field { flex: none; box-sizing: border-box; display: flex; align-items: center; gap: 6px; height: 28px; margin-left: 20px; font-size: 12px; border-bottom: 1px solid var(--hair); color: var(--second); }
    .field span { color: rgba(255,255,255,.85); }
    .field .to { padding: 0 6px; border-radius: 3px; background: rgba(0,145,255,.36); }
    .text { padding: 14px 20px 0; font-size: 15px; }
    .Notes .text { --caret: #ffd600; padding-top: 6px; }
    .when { text-align: center; font-size: 10px; color: rgba(255,255,255,.42); }
    .text b { display: block; margin: 6px 0 2px; font-size: 19px; line-height: 24px; }
    /* The lines must not rebalance as words arrive, or a word jumps to the next line and back. */
    .doc { text-wrap: wrap; }
    /* Keeps a line in the empty document, so the cursor doesn't drop when the first word comes. */
    .doc::before { content: "\\200b"; }
    .ghost { color: rgba(236,235,231,.4); }
    .ghost.unheard { visibility: hidden; }
    .ghost > span { animation: heard .12s linear backwards; }
    @keyframes heard { from { opacity: 0; } }
    /* Takes no room, since it moves through words as they are typed. */
    .caret { --h: 1.1em; position: relative; top: .13em; }
    .caret::before { content: ""; position: absolute; top: 0; left: -.75px; width: 1.5px; height: var(--h); background: var(--caret, #0a84ff); animation: blink 1.1s steps(1) infinite; }
    @keyframes blink { 50% { opacity: 0; } }
    /* The red mark at the cursor's foot while a dictation records (RecordingCaretController.swift). */
    .caret.rec::after { content: ""; position: absolute; top: calc(var(--h) - 5px); left: -1px; width: 2px; height: 5px; border-radius: 1px; background: linear-gradient(to top, #ff4245 30%, transparent); }
    @media (prefers-reduced-motion: reduce) { .ghost > span, .caret::before { animation: none; } }
    .paused .caret::before { animation: none; }
    .keys { display: flex; gap: 6px; }
    .stage { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); align-items: center; min-height: 58px; margin-top: 14px; }
    .stage aria-pill { grid-column: 2; justify-self: center; align-self: end; margin-bottom: -4px; transition: opacity .3s; }
    .stage .keys { grid-column: 3; justify-self: end; align-self: end; margin: 0 0 -4px; }
    @container (max-width: 560px) { .stage { grid-template-columns: 1fr; justify-items: center; gap: 16px; } .stage aria-pill, .stage .keys { grid-column: 1; justify-self: center; } .stage aria-pill { margin-bottom: 0; } .stage .keys { grid-row: 1; } .stage .keys, .stage .cast { zoom: .72; } .stage .cast { grid-column: 1; justify-self: center; grid-row: 1; } .scene { aspect-ratio: 3 / 4; } .window { flex: none; width: 100%; height: auto; min-height: 80%; padding-bottom: 8px; } .scene .caption { justify-content: flex-start; padding: 0 72px 0 0; text-align: left; } }
    .caption { display: flex; align-items: center; justify-content: center; min-height: 2.9em; margin: 0 0 12px; padding: 0 76px; text-align: center; color: rgba(236,235,231,.82); font-size: 13px; }
    button { position: absolute; top: 10px; right: 10px; border: 0; border-radius: 6px; padding: 4px 9px; cursor: pointer;
      font: 12px -apple-system, system-ui, sans-serif; color: rgba(236,235,231,.75); background: rgba(236,235,231,.1); }
    button:hover { background: rgba(236,235,231,.18); }
  `;
  // Keycap faces, and widths in key units, as AriaKeySpot.swift draws them in
  // clients/Aria/Setup/Pages. Listed in Apple's modifier order.
  const KEYS = {
    opt: { sym: "⌥", name: "option" },
    shift: { sym: "⇧", name: "shift", w: 2.3 },
    cmd: { sym: "⌘", name: "command", w: 1.25 },
  };
  const keycap = ([sym, name], attrs = "") =>
    `<span class="kc"${attrs}>${name ? `<b>${sym}</b><span>${name}</span>` : `<b class="solo">${sym}</b>`}</span>`;
  const keyRow = (keyset) => `<div class="keys" aria-hidden="true">${keyset.map((k) =>
    keycap([KEYS[k].sym, KEYS[k].name], ` data-k="${k}" style="width:${(KEYS[k].w || 1) * 44}px"`)).join("")}</div>`;

  const TOOL = {
    compose: '<path d="M10.4 4H6a2.5 2.5 0 0 0-2.5 2.5V14A2.5 2.5 0 0 0 6 16.5h7.5A2.5 2.5 0 0 0 16 14V9.6M8.2 11.8l.6-2.2 6.9-6.9 1.6 1.6-6.9 6.9z"/>',
    format: '<text x="10" y="15" text-anchor="middle">Aa</text>',
    checklist: '<circle cx="5" cy="6" r="2.4"/><path d="M3.9 6l.8.9 1.4-1.7"/><circle cx="5" cy="14" r="2.4"/><path d="M10 6h7.5M10 14h7.5"/>',
    table: '<rect x="2.5" y="4" width="15" height="12" rx="2.2"/><path d="M2.5 8h15M2.5 12h15M10 4v12"/>',
    clip: '<path d="M14.8 8.6l-5.9 5.9a3 3 0 0 1-4.3-4.3l6.7-6.7a2 2 0 0 1 2.9 2.9l-6.5 6.5a1 1 0 0 1-1.5-1.5l5.4-5.4"/>',
    share: '<path d="M7 8H5.8A1.8 1.8 0 0 0 4 9.8v5A1.8 1.8 0 0 0 5.8 16.6h8.4a1.8 1.8 0 0 0 1.8-1.8v-5A1.8 1.8 0 0 0 14.2 8H13M10 12V2.6M7.2 5.2 10 2.4l2.8 2.8"/>',
    more: '<path class="dots" d="M4.6 10h.01M10 10h.01M15.4 10h.01"/>',
    reply: '<path d="M8.3 3.8 2.6 9.2l5.7 5.4v-3.2c4.2-.1 6.9.9 8.8 3.9-.3-5.2-3.4-8.2-8.8-8.4z"/>',
    emoji: '<circle cx="10" cy="10" r="7.2"/><path d="M6.7 11.2h6.6a3.4 3.4 0 0 1-6.6 0z"/><path class="dots" d="M7.6 7.9h.01M12.4 7.9h.01"/>',
    send: '<path d="M10 16.2V4M4.8 9.2 10 4l5.2 5.2"/>',
  };
  const capsule = (names, cls = "") => `<span class="capsule${cls}">${names.map((n) => `<svg viewBox="0 0 20 20" aria-hidden="true">${TOOL[n]}</svg>`).join("")}</span>`;
  // The typed letters, the cursor, the letters still to type, and the words only heard.
  const DOC = '<div class="doc"><span></span><i class="caret"></i><span class="ghost"></span><span class="ghost"></span></div>';
  const APPS = {
    Notes: `<div class="toolbar">${capsule(["compose"])}${capsule(["format", "checklist", "table", "clip"])}${capsule(["share", "more"])}</div>
      <div class="text"><div class="when">December 20, 2026 at 9:41 AM</div><b>Release plan</b>${DOC}</div>`,
    Mail: `<div class="toolbar">${capsule(["send"], " send")}${capsule(["reply", "format", "emoji", "clip"])}</div>
      <div class="field">To: <span class="to">Sam Rivera</span></div><div class="field">Subject: <span>Release</span></div>
      <div class="text">${DOC}</div>`,
  };

  class AriaPillRun extends HTMLElement {
    connectedCallback() {
      const scene = SCENES[this.getAttribute("script")] || SCENES.dictation;
      this.scene = scene;
      const keyset = [...new Set(scene.steps.flatMap((s) => (s.key ? s.key.split("+") : [])))];
      const order = Object.keys(KEYS);
      keyset.sort((a, b) => order.indexOf(a) - order.indexOf(b));
      this.attachShadow({ mode: "open" }).innerHTML = `<style>${SCENE_CSS}</style>
        <div class="scene${scene.hideApp ? " tall" : ""}">
          <button type="button" aria-label="Pause">Pause</button>
          <div class="caption"></div>
          <div class="main"><div class="window ${scene.app}" aria-hidden="true">${LIGHTS}${APPS[scene.app]}</div>${scene.steps.some((s) => s.window) ? `<div class="palette"><aria-window view="home" app="${esc(scene.app)}" bare></aria-window></div>` : ""}</div>
          <div class="stage"><aria-pill style="opacity:0"></aria-pill>${scene.steps.some((s) => s.cast) ? '<div class="cast" aria-hidden="true"></div>' : keyRow(keyset)}</div>
        </div>`;
      const $ = (s) => this.shadowRoot.querySelector(s);
      this.palette = $(".palette");
      if (this.palette) {
        const main = $(".main");
        new ResizeObserver(() => {
          const k = Math.min(1, main.clientWidth / 760, main.clientHeight / 480);
          const spare = main.clientHeight - 480 * k;
          this.palette.style.setProperty("--k", k);
          this.palette.style.top = `${(spare / 2) * (1 - 0.35)}px`;
        }).observe(main);
      }
      this.words = scene.text ? scene.text.split(" ") : SPOKEN;
      this.cast = $(".cast"); this.window = $("aria-window"); this.main = $(".main");
      this.doc = $(".doc"); this.pill = $("aria-pill"); this.caption = $(".caption");
      this.keys = [...this.shadowRoot.querySelectorAll(".kc[data-k]")];
      this.button = $("button");
      this.playing = !reduceMotion.matches;
      this.button.addEventListener("click", () => this.toggle());
      this.t = 0; this.index = -1; this.state = {};
      this.apply(0);
      this.syncPlaying();
      seen.observe(this);
    }
    disconnectedCallback() { seen.unobserve(this); live.delete(this); }
    toggle() { this.playing = !this.playing; this.syncPlaying(); }
    syncPlaying() {
      this.button.textContent = this.playing ? "Pause" : "Play";
      this.button.setAttribute("aria-label", this.playing ? "Pause" : "Play");
      this.pill.toggleAttribute("paused", !this.playing);
      this.main.classList.toggle("paused", !this.playing);
    }
    showPill(shown) {
      this.pill.style.opacity = shown ? 1 : 0;
      if (shown) this.pill.removeAttribute("aria-hidden");
      else this.pill.setAttribute("aria-hidden", "true");
    }

    tick(dt) {
      if (!this.playing) return;
      this.t += dt;
      const steps = this.scene.steps;
      while (this.index + 1 < steps.length && steps[this.index + 1].at <= this.t) this.apply(this.index + 1);
      const held = this.pressAt !== undefined && this.t - this.pressAt < 0.45;
      for (const k of this.keys) k.classList.toggle("down", held && this.pressed.includes(k.dataset.k));
      this.letters += dt / LETTER;
      this.write();
    }

    write() {
      const { typed, heard } = this.state, text = this.words.join(" "), due = this.words.slice(0, typed).join(" ").length;
      this.letters = reduceMotion.matches ? due : Math.min(this.letters, due);
      const ink = text.slice(0, Math.floor(this.letters)), [inkEl, caret, dueEl, heardEl] = this.doc.children;
      if (inkEl.textContent !== ink) {
        inkEl.textContent = ink;
        // Reinserting the cursor restarts its blink, so it stays solid while letters land.
        this.doc.insertBefore(caret, dueEl);
      }
      const rest = text.slice(ink.length, due);
      if (dueEl.textContent !== rest) dueEl.textContent = rest;
      // Only words heard while dictating show faint. The rest are hidden but keep
      // their space, so a half-typed word doesn't jump lines.
      dueEl.classList.toggle("unheard", typed > heard);
      // Words already showing stay in place, so only a newly heard one fades in.
      for (const el of [...heardEl.children]) if (el.dataset.i < typed || el.dataset.i >= heard) el.remove();
      for (let i = typed + heardEl.children.length; i < heard; i++) {
        const el = Object.assign(document.createElement("span"), { textContent: (i ? " " : "") + this.words[i] });
        el.dataset.i = i;
        heardEl.append(el);
      }
    }

    apply(i) {
      const step = this.scene.steps[i];
      this.index = i;
      if (step.end) { this.t = 0; this.index = -1; this.state = {}; this.apply(0); return; }
      if (i === 0) {
        this.state = { typed: 0, heard: 0 };
        this.letters = 0;
        this.pressAt = undefined;
        this.pillAttrs = undefined;
        this.showPill(false);
        if (this.palette) { this.palette.classList.remove("on"); this.main.classList.remove("covered"); }
        if (this.window) { this.window.setAttribute("view", "home"); this.window.setAttribute("query", ""); this.window.removeAttribute("menu"); this.window.removeAttribute("step"); }
      }
      if (step.key) { this.pressAt = this.t; this.pressed = step.key.split("+"); }
      if ("typed" in step) this.state.typed = step.typed;
      if ("heard" in step) this.state.heard = step.heard;
      if (step.caption) this.caption.textContent = step.caption;
      if ("windowStep" in step) this.window.setAttribute("step", step.windowStep);
      if ("window" in step) { this.palette.classList.toggle("on", step.window); this.main.classList.toggle("covered", step.window); }
      if ("query" in step) this.window.setAttribute("query", step.query);
      if ("view" in step) this.window.setAttribute("view", step.view);
      if ("menu" in step) this.window.toggleAttribute("menu", step.menu);
      if (this.cast && (step.cast || i === 0)) {
        this.cast.innerHTML = (step.cast || []).map((cap) => keycap(cap)).join("");
      }
      if (step.pill === null) this.showPill(false);
      else if (step.pill) {
        const keep = step.pill.state ? {} : this.pillAttrs || {};
        this.pillAttrs = { ...keep, ...step.pill };
        for (const n of AriaPill.observedAttributes) if (!(n in this.pillAttrs)) this.pill.removeAttribute(n);
        if (step.pill.clock !== undefined) this.pill.removeAttribute("clock");
        for (const [n, v] of Object.entries(this.pillAttrs)) this.pill.setAttribute(n, v);
        this.showPill(true);
      }
      // A question or a prompt records too, but its spoken words don't land at the cursor.
      const { state, glow, prompt } = this.pillAttrs || {};
      this.doc.querySelector(".caret").classList.toggle("rec", state === "recording" && glow === undefined && !prompt);
      this.write();
    }
  }
  customElements.define("aria-pill-run", AriaPillRun);

  // ---------------------------------------------------------------- window
  // Sizes from Palette/PalettePanel.swift and its rows. Font sizes are macOS
  // text styles: title3 15, body 13, headline 13 bold, callout 12, caption 10.
  const WINDOW_CSS = `
    :host { display: block; margin: 1.6em 0; }
    .backdrop { border-radius: 14px; padding: 28px; overflow: hidden; ${GROUND} }
    .bare { padding: 0; background: none; box-shadow: none; border-radius: 0; overflow: visible; }
    :host([bare]) { margin: 0; }
    .panel { position: relative; max-width: 760px; height: 480px; display: flex; flex-direction: column; gap: 8px; margin: 0 auto;
      --ink: 236,235,231; --secondary: rgba(var(--ink),.76); --tag: rgba(var(--ink),.1); color: rgb(var(--ink));
      font: 13px/1.3 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; -webkit-font-smoothing: antialiased; }
    .search, .head, .page { position: relative; border-radius: 25px; box-shadow: 0 18px 44px -8px rgba(0,0,0,.5);
      background: radial-gradient(80% 80px at 50% 0, rgba(255,255,255,.1), transparent), rgba(19,19,20,.84);
      -webkit-backdrop-filter: blur(16px) saturate(1.5); backdrop-filter: blur(16px) saturate(1.5); }
    .page { flex: 1; min-height: 0; display: flex; flex-direction: column;
      -webkit-backdrop-filter: blur(34px) saturate(1.5); backdrop-filter: blur(34px) saturate(1.5); }
    :is(.search, .head, .page, .row.sel, .item.sel)::after { content: ""; position: absolute; inset: 0; border-radius: inherit; padding: 1.2px; pointer-events: none;
      background: radial-gradient(160px 55px at 18% 0, rgba(255,255,255,.7), transparent 72%), linear-gradient(rgba(255,255,255,.4), rgba(255,255,255,.08) 45%, rgba(255,255,255,.2));
      -webkit-mask: linear-gradient(#000 0 0) content-box exclude, linear-gradient(#000 0 0); mask: linear-gradient(#000 0 0) content-box exclude, linear-gradient(#000 0 0); }
    .search, .head { flex: none; display: flex; align-items: center; height: 50px; padding: 0 20px; }
    .search { gap: 10px; font-size: 15px; }
    .search:has(.back), .head { gap: 10px; padding-left: 10px; }
    .head { box-sizing: border-box; }
    .search .icon { width: 18px; height: 18px; color: var(--secondary); }
    .search:has(.control) { padding-right: 10px; }
    .control { flex: none; display: grid; margin-left: auto; }
    .control > span { grid-area: 1 / 1; display: grid; place-items: center; width: 30px; height: 30px; }
    .send { border-radius: 50%; background: rgba(var(--ink),.18); }
    .search .send .icon { color: rgb(var(--ink)); }
    .placeholder { color: var(--secondary); }
    .search .caret { width: 1.5px; height: 18px; margin-left: -6px; background: #4986d4; }
    .chip { display: inline-flex; align-items: center; gap: 5px; max-width: 160px; padding: 3px 9px; border-radius: 99px;
      background: var(--tag); font-size: 12px; color: rgba(var(--ink),.85); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
    .chip .icon { width: 12px; height: 12px; flex: none; }
    .pills { flex: none; display: flex; align-items: center; gap: 6px; padding: 10px 20px 0; }
    .pills span { display: inline-flex; align-items: center; justify-content: center; box-sizing: border-box; min-width: 40px; padding: 0 8px; height: 22px; border-radius: 99px; font-size: 12px;
      background: var(--tag); color: rgba(var(--ink),.92); }
    .pills span.on { background: rgb(var(--ink)); color: #111214; }
    .pills .icon { width: 14px; height: 14px; }
    .pills .assistant { width: 16px; height: 16px; background: currentColor; mask: var(--mark) center / contain no-repeat; }
    .list { flex: 1; min-height: 0; overflow: hidden; padding: 10px;
      --fade: linear-gradient(transparent 5px, #000 10px calc(100% - 10px), transparent); -webkit-mask: var(--fade); mask: var(--fade); }
    .day:first-child { padding-top: 0; }
    .day { padding: 10px 10px 4px; font-size: 10px; font-weight: 600; color: var(--secondary); }
    .row { display: flex; align-items: center; gap: 10px; min-height: 36px; padding: 0 10px; border-radius: 15px; }
    .row.sel { position: relative; background: linear-gradient(rgba(255,255,255,.17), rgba(255,255,255,.12)); box-shadow: 0 3px 12px -4px rgba(0,0,0,.45); }
    :is(.row, .item).sel::after { padding: 1px; background: radial-gradient(180px 40px at 22px 0, rgba(255,255,255,.62), transparent 72%), linear-gradient(rgba(255,255,255,.22), rgba(255,255,255,.05) 55%, rgba(255,255,255,.15)); }
    .row.sel :is(.icon, .detail) { color: rgba(var(--ink),.92); }
    .row .value { display: inline-block; width: 110px; text-align: right; font-size: 13px; color: rgb(var(--ink)); }
    .row.sel .cap { color: rgb(var(--ink)); }
    .row .icon { width: 16px; height: 16px; flex: none; color: var(--secondary); margin: 0 2px; }
    .row .text { flex: 1; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
    .row .detail { font-size: 10px; color: var(--secondary); white-space: nowrap; }
    .cap { display: inline-grid; place-items: center; min-width: 18px; height: 18px; padding: 0 4px; box-sizing: border-box; border-radius: 4px;
      background: var(--tag); font-size: 10px; font-weight: 600; color: rgba(var(--ink),.92); font-variant-numeric: tabular-nums; }
    .footer { flex: none; display: flex; align-items: center; justify-content: flex-end; gap: 14px; height: 32px; padding: 0 20px 10px; box-sizing: border-box;
      font-size: 10px; color: var(--secondary); }
    .footer span { display: inline-flex; align-items: center; gap: 6px; }
    .footer .rule { width: .5px; height: 16px; background: rgba(var(--ink),.15); }
    .footer .cap { font-weight: 500; }
    .menu { position: absolute; right: 10px; bottom: 36px; width: 260px; padding: 6px; box-sizing: border-box; border-radius: 21px; font-size: 13px;
      background: rgba(26,26,27,.97); box-shadow: 0 4px 24px rgba(0,0,0,.33), inset 0 0 0 1px var(--tag); }
    .menu .item { display: flex; align-items: center; justify-content: space-between; min-height: 28px; padding: 0 8px; border-radius: 15px; }
    .menu .item.sel { position: relative; background: linear-gradient(rgba(255,255,255,.12), rgba(255,255,255,.05)); }
    .menu .note { padding: 6px 8px 2px; font-size: 10px; color: var(--secondary); }
    .title { flex: none; display: flex; align-items: center; gap: 10px; height: 22px; padding: 10px 20px 0; }
    .back { flex: none; display: grid; place-items: center; width: 30px; height: 30px; padding: 0 1px 3px 0; box-sizing: border-box; border-radius: 50%;
      background: var(--tag); font-size: 17px; }
    :is(.head, .title) .name { flex: 1; font-size: 13px; font-weight: 700; }
    .title .from { display: inline-flex; align-items: center; gap: 5px; min-width: 0; font-size: 12px; color: var(--secondary);
      white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
    .title .from .icon { width: 12px; height: 12px; flex: none; }
    .body { flex: 1; min-height: 0; padding: 16px 28px; font-size: 13px; line-height: 1.45; box-sizing: border-box; }
    .head .clock { font-size: 12px; color: var(--secondary); font-variant-numeric: tabular-nums; }
    .chat { flex: 1; min-height: 0; display: flex; flex-direction: column; gap: 2px; padding: 12px 18px 12px 48px; }
    .bubble { align-self: flex-end; max-width: calc(100% - 160px); padding: 7px 12px; border-radius: 15px; background: var(--tag); }
    .answer { margin-top: 6px; line-height: 1.6; }
    .answer code { font: 12px ui-monospace, SFMono-Regular, Menlo, monospace; }
    .working { display: inline-flex; align-items: center; gap: 6px; font-size: 12px; color: var(--secondary); }
    .spin { width: 10px; height: 10px; border-radius: 50%; border: 1.5px solid rgba(var(--ink),.18); border-top-color: rgba(var(--ink),.65); box-sizing: border-box; }
    .when { margin-top: 6px; font-size: 10px; color: var(--secondary); }
    /* CallOpenView.swift: the opened pill is a smaller search bar. */
    .panel.view-call { max-width: 360px; height: 460px; gap: 6px; }
    .panel.view-call :is(.head, .page) { border-radius: 19px; }
    .panel.view-call .head { height: 38px; padding: 0 16px 0 8px; gap: 8px; }
    .panel.view-call .back { width: 22px; height: 22px; padding-bottom: 2px; font-size: 14px; }
    .panel.view-call .name { font-size: 12px; font-weight: 600; }
    .panel.view-call .when { margin: 0; font-size: 11px; font-weight: 500; }
    .panel.view-call .pills { margin: 0 14px; padding: 10px 0 0; overflow-x: auto; scrollbar-width: none; }
    .panel.view-call .pills span { flex: none; max-width: 100%; white-space: nowrap; }
    .panel.view-call .footer { gap: 12px; height: 30px; padding: 0 14px 8px; }
    .panel.view-call .footer .cap { min-width: 15px; height: 15px; }
    .note-text { flex: 1; min-height: 0; overflow: hidden; padding: 16px 16px 0; line-height: 1.45; }
    .note-text h4 { margin: 0 0 3px; font-size: 13px; }
    .note-text ul { margin: 0 0 12px; padding-left: 17px; }
    .footer .note { margin-right: auto; display: inline-flex; gap: 3px; min-width: 0; white-space: nowrap; }
    .footer .note a { color: rgb(var(--ink)); text-decoration: none; overflow: hidden; text-overflow: ellipsis; }
  `;

  const HISTORY = [
    { day: "Today", symbol: "mic", text: ENTRY, detail: "Notes · 9:41 AM" },
    { day: "Today", symbol: "bubbles", text: "What changed in the release notes?", detail: "aria · 9:30 AM" },
    { day: "Today", symbol: "waveform", text: "Release planning call", detail: "32 min, 10 sec · 9:00 AM" },
    { day: "Yesterday", symbol: "mic", text: "Thanks, I'll send the draft tonight.", detail: "Mail · 6:12 PM" },
    { day: "Yesterday", symbol: "mic", text: "Book the room for Thursday at 3.", detail: "Slack · 2:47 PM" },
  ];
  const PANE_ICON = {
    gear: ICON.gear,
    mic: ICON.mic,
    waveform: ICON.waveform,
    keyboard: `<rect ${P} x="1.6" y="4" width="12.8" height="8" rx="1.6"/><path ${P} d="M4 6.6h.01M6.6 6.6h.01M9.4 6.6h.01M12 6.6h.01M5 9.4h6"/>`,
    star: `<path ${P} d="M2 4h7M2 7.4h5M2 10.8h4"/><path ${P} d="M11.6 7.6l.9 1.8 2 .3-1.45 1.4.35 2-1.8-.95-1.8.95.35-2-1.45-1.4 2-.3z"/>`,
    grid: `<rect ${P} x="2" y="2" width="5" height="5" rx="1.2"/><rect ${P} x="9" y="2" width="5" height="5" rx="1.2"/><rect ${P} x="2" y="9" width="5" height="5" rx="1.2"/><rect ${P} x="9" y="9" width="5" height="5" rx="1.2"/>`,
    hand: `<path ${P} d="M5.2 8V3.4a1 1 0 0 1 2 0V7.4M7.2 7V2.6a1 1 0 0 1 2 0V7.2M9.2 7.4V3.6a1 1 0 0 1 2 0v5.2c0 2.8-1.7 4.8-4.2 4.8-1.8 0-2.9-.9-3.8-2.4L1.9 8.9a1 1 0 0 1 1.6-1.1L5.2 9.6"/>`,
    iphone: `<rect ${P} x="4.4" y="1.6" width="7.2" height="12.8" rx="1.8"/><path ${P} d="M7.2 3.4h1.6"/>`,
    info: `<circle ${P} cx="8" cy="8" r="6.2"/><path ${P} d="M8 7.4v3.6M8 5h.01"/>`,
  };
  const SETTINGS_GROUPS = [
    [["General", "gear"]],
    [["Recognition", "waveform"], ["Dictation", "mic"], ["Shortcuts", "keyboard"], ["Prompts", "star", "list"], ["Apps", "grid", "list"]],
    [["Privacy", "hand"], ["Phone", "iphone"]],
    [["About", "info"]],
  ];
  // PaletteSectionPills: All, then one symbol per history section.
  const SECTION_ICONS = ["mic", "waveform", "bubble"];
  // Setting.Section: the pages with settings of their own, then the file.
  const SETTING_ICONS = [...SETTINGS_GROUPS.flat().filter(([, , holds]) => holds !== "list").map(([, symbol]) => symbol), "doc"];
  const pills = (labels) => `<div class="pills"><span class="on">All</span>${labels.map((label) => `<span>${label}</span>`).join("")}</div>`;
  const assistantMark = (name) => `<i class="assistant" aria-hidden="true" style="--mark:url(assets/assistants/${name}.svg)"></i>`;
  // A dictation row's actions: the order from PaletteActions, the keys from PanelKey.
  const ROW_ACTIONS = [["Copy", "⌘C"], ["Run Prompt", "⇥"], ["Rename", "⌘E"], ["Delete…", "⌘⌫"], ["Open", "⌘↩"]];
  const QUESTION = "What changed since the last release?";
  const ANSWER = "Two fixes: <code>aria-stt</code> no longer drops words after a long pause, and models load faster.";
  const cap = (key) => `<b class="cap">${key}</b>`;
  const RULE = "rule";
  const footer = (items, note = "") =>
    `<div class="footer">${note}${items.map((item) => (item === RULE ? '<i class="rule"></i>' : `<span>${item[0]} ${item.slice(1).map(cap).join(" ")}</span>`)).join("")}</div>`;
  const row = (symbol, text, trailing, selected) =>
    `<div class="row${selected ? " sel" : ""}">${icon(symbol)}<span class="text">${esc(text)}</span><span class="detail">${trailing}</span></div>`;
  const control = (symbol) => `<span class="control"><span class="${symbol}">${icon(symbol)}</span></span>`;
  const ask = (hint, trailing = "") => `<div class="search"><span class="back">‹</span><span class="placeholder">${hint}</span>${trailing}</div>`;
  const VIEWS = {
    home: ({ query = "", app = "Notes", menu = false, step }) => {
      if (query.startsWith("/")) return VIEWS.commands({ query });
      const term = query.trim().toLowerCase();
      const rows = term ? HISTORY.filter((r) => r.text.toLowerCase().includes(term)) : HISTORY;
      let day = null;
      const list = rows.map((r, i) => `${r.day !== day ? `<div class="day">${(day = r.day)}</div>` : ""}${row(r.symbol, r.text, esc(r.detail), i === 0)}`).join("");
      const field = query ? `<span>${esc(query)}</span><i class="caret"></i>` : '<span class="placeholder">Type / for commands, search history, or start a chat</span>';
      const chat = term ? row("bubble", "Start New Chat", "Claude Code", !rows.length) : "";
      const actions = rows.length ? [["Run Prompt", "⇥"]] : [];
      if (term) actions.push(["Add Word", "⌘D"]);
      if (rows.length) actions.push(["Actions", "⌘K"]);
      actions.push(RULE, [step === "recording" ? "Stop Dictation" : rows.length ? `Type into ${esc(app)}` : "Send to Claude Code", "↩"]);
      return `
      <div class="search">${icon("search")}${field}${control(term ? "send" : step === "recording" ? "stop" : "mic")}</div>
      ${pills(SECTION_ICONS.map(icon))}
      <div class="list">${list}${chat}</div>
      ${footer(actions)}
      ${menu ? `<div class="menu">${ROW_ACTIONS.map(([t, k], i) => `<div class="item${i ? "" : " sel"}"><span>${t}</span>${cap(k)}</div>`).join("")}<div class="note">⌘1–9 runs that prompt on this.</div></div>` : ""}`;
    },
    result: ({ app = "Notes" }) => `
      ${ask("Ask about this result")}
      <div class="title"><span class="name">Polish</span><span class="from">${icon("mic")}${esc(ENTRY)}</span></div>
      <div class="body">${esc(POLISHED)}</div>
      ${footer([["Copy", "⌘C"], RULE, [`Type into ${esc(app)}`, "↩"]])}`,
    commands: ({ query = "" }) => {
      if (query.length > 1) return `
      <div class="search">${icon("search")}<span>${esc(query)}</span><i class="caret"></i></div>
      <div class="list">
        ${row("sparkles", "draft", "Skill", true)}
        ${row("textBubble", "Draft a reply", "Prompt")}
      </div>
      ${footer([["Use in Chat", "⇥", "↩"]], '<span class="note">Esc to search everything</span>')}`;
      return `
      <div class="search">${icon("search")}<span>/</span><i class="caret"></i><span class="placeholder">Search commands, prompts, and skills</span></div>
      <div class="list">
        ${row("waveform", "Transcribe", "", true)}
        ${row("mic", "New Dictation", "")}
        ${row("bubble", "Ask Claude Code", "")}
        ${row("textBubble", "Polish", "Prompt")}
        ${row("textBubble", "Summarize", "Prompt")}
        ${row("textBubble", "Translate", "Prompt")}
        ${row("textBubble", "Shorten", "Prompt")}
        ${row("textBubble", "Draft a reply", "Prompt")}
        ${row("newPrompt", "New Prompt…", "")}
        ${row("mic", "Choose Microphone…", "")}
        ${row("sparkles", "Choose Assistant Model…", "")}
      </div>
      ${footer([["Start", "↩"]], '<span class="note">Esc to search everything</span>')}`;
    },
    models: () => `
      <div class="search">${icon("search")}<span class="chip">${icon("sparkles")}Model</span><span class="placeholder">Search models or assistants</span></div>
      ${pills([assistantMark("claude"), assistantMark("codex"), assistantMark("antigravity"), icon("mac")])}
      <div class="list">
        ${row("sparkles", "Assistant Default", "Claude Code")}
        ${row("checkmark", "Sonnet", "Claude Code", true)}
        ${row("sparkles", "Opus", "Claude Code")}
        ${row("sparkles", "Assistant Default", "Codex")}
        ${row("sparkles", "GPT-5.5", "Codex")}
        ${row("sparkles", "qwen:latest", "Local Provider · 127.0.0.1:11434")}
        ${row("gear", "Antigravity", "Signed out")}
      </div>
      ${footer([["Set as Default", "↩"]], '<span class="note">Assistant Settings…</span>')}`,
    settings: () => `
      <div class="search">${icon("search")}<span class="chip">${icon("gear")}Settings</span><span>mute</span><i class="caret"></i></div>
      ${pills(SETTING_ICONS.map(icon))}
      <div class="list">
        ${row("mic", "Mute while recording", 'Dictation<span class="value">On</span>', true)}
      </div>
      ${footer([["Open in Settings", "⌘,"], RULE, ["Turn Off", "↩"]], '<span class="note">Mutes other apps until recording stops.</span>')}`,
    prompts: () => `
      <div class="search">${icon("search")}<span class="chip">${icon("mic")}${esc(ENTRY)}</span><span class="placeholder">Search prompts</span></div>
      <div class="list">
        ${row("textBubble", "Polish", cap(1), true)}
        ${row("textBubble", "Summarize", cap(2))}
        ${row("textBubble", "Reply", cap(3))}
        ${row("textBubble", "Translate to French", cap(4))}
      </div>
      ${footer([["Run Prompt", "↩"]])}`,
    chat: ({ step = "", app = "Notes" }) => `
      ${step ? ask("Replying…") : ask("Ask a follow-up", control("mic"))}
      <div class="title"><span class="name">${esc(QUESTION)}</span><span class="from">Claude Code · aria</span></div>
      <div class="chat">
        <div class="bubble">${esc(QUESTION)}</div>
        ${step ? `<div class="answer working"><i class="spin"></i>${esc(step)}</div>` : `<div class="answer">${ANSWER}</div><div class="when">9:41 AM</div>`}
      </div>
      ${step
        ? footer([["Stop", "⌘."], ["Actions", "⌘K"]])
        : footer([["Copy", "⌘C"], ["Actions", "⌘K"], RULE, [`Type into ${esc(app)}`, "↩"]])}`,
    call: () => `
      <div class="head"><span class="back">×</span><span class="name">Zoom call</span><span class="when">4:14 PM</span></div>
      <div class="pills"><span class="on">${icon("alignLeft")}&nbsp;Note</span><span>${icon("waveform")}</span><span>${icon("bubble")}</span></div>
      <div class="note-text">
        <h4>Decided</h4><ul><li>Ship on Monday with the download fix.</li></ul>
        <h4>Who does what</h4><ul><li>You: send Maya the signing key today.</li><li>You: write the release notes before the weekend.</li></ul>
        <h4>Still open</h4><ul><li>Should we switch to the new site design?</li></ul></div>
      ${footer([["Ask", "↩"], ["Copy", "⌘C"], ["Actions", "⌘K"]], '<span class="note">11 min, 40 sec</span>')}`,
  };

  class AriaWindow extends HTMLElement {
    static observedAttributes = ["query", "app", "view", "menu", "step"];
    connectedCallback() { this.render(); }
    attributeChangedCallback() { if (this.shadowRoot) this.render(); }
    render() {
      const view = VIEWS[this.getAttribute("view")] || VIEWS.home;
      const bare = this.hasAttribute("bare") ? " bare" : "";
      const state = { query: this.getAttribute("query") || "", app: this.getAttribute("app") || "Notes", menu: this.hasAttribute("menu"), step: this.getAttribute("step") || "" };
      const root = this.shadowRoot || this.attachShadow({ mode: "open" });
      const previous = root.querySelector(".control > span");
      root.innerHTML = `<style>${WINDOW_CSS}</style><div class="backdrop${bare}"><div class="panel view-${esc(this.getAttribute("view") || "home")}" role="img" aria-label="${esc(this.getAttribute("label") || "The search bar")}">${view(state)}</div></div>`;
      const panel = root.querySelector(".panel");
      const page = document.createElement("div");
      page.className = "page";
      while (panel.children.length > 1) page.append(panel.children[1]);
      panel.append(page);
      const current = panel.querySelector(".control > span");
      if (previous && current && previous.className !== current.className && !reduceMotion.matches) {
        current.after(previous);
        const fade = { duration: 150, easing: "ease-in-out" };
        current.animate({ opacity: [0, 1] }, fade);
        previous.animate({ opacity: [1, 0] }, fade).onfinish = () => previous.remove();
      }
    }
  }
  customElements.define("aria-window", AriaWindow);

  // ---------------------------------------------------------------- menu bar
  // The menu the icon opens, from App/AriaApp.swift.
  class AriaMenu extends HTMLElement {
    connectedCallback() {
      this.attachShadow({ mode: "open" }).innerHTML = `<style>
        :host { display: block; margin: 1.6em 0; }
        .backdrop { display: flex; justify-content: flex-end; padding: 0; border-radius: 14px; overflow: hidden;
          ${GROUND} }
        .bar { position: absolute; left: 0; right: 0; top: 0; height: 26px; display: flex; justify-content: flex-end; align-items: center; gap: 16px;
          padding: 0 18px; background: rgba(30,30,32,.75); color: #ecebe7; font: 13px -apple-system, BlinkMacSystemFont, system-ui, sans-serif; }
        .wrap { position: relative; width: 100%; padding: 34px 28px 28px; display: flex; justify-content: flex-end; }
        .icon { display: grid; place-items: center; width: 28px; height: 22px; border-radius: 5px; background: rgba(236,235,231,.18); }
        aria-menubar-icon { width: 18px; height: 18px; }
        .menu { width: 280px; padding: 8px; box-sizing: border-box; border-radius: 12px; color: #ecebe7;
          background: rgba(40,40,42,.96); box-shadow: 0 18px 50px rgba(0,0,0,.5), inset 0 0 0 .5px rgba(236,235,231,.18);
          font: 13px/1.3 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; -webkit-font-smoothing: antialiased; margin-right: 52px; }
        .head { display: flex; align-items: center; justify-content: space-between; padding: 8px; }
        .title { font-weight: 600; }
        .status { display: flex; align-items: center; gap: 5px; margin-top: 2px; font-size: 12px; color: rgba(236,235,231,.6); }
        .dot { width: 7px; height: 7px; border-radius: 50%; background: #34c759; }
        .switch { width: 26px; height: 15px; border-radius: 8px; background: #4986d4; position: relative; }
        .switch::after { content: ""; position: absolute; right: 1.5px; top: 1.5px; width: 12px; height: 12px; border-radius: 50%; background: #fff; }
        hr { border: 0; height: .5px; margin: 5px 8px; background: rgba(236,235,231,.14); }
        .item { display: flex; justify-content: space-between; align-items: center; padding: 3px 8px; border-radius: 5px; }
        .key { color: rgba(236,235,231,.5); }
        @media (max-width: 560px) { .wrap { padding: 34px 12px 20px; justify-content: center; } .menu { margin-right: 0; } }
      </style>
      <div class="backdrop" role="img" aria-label="The Aria menu: a switch showing Aria is running, Settings, Check for Updates, and Quit Aria.">
        <div class="wrap"><div class="bar"><span class="icon"><aria-menubar-icon state="ready"></aria-menubar-icon></span><span>Tue 9:41 AM</span></div>
        <div class="menu">
          <div class="head"><div><div class="title">Aria</div><div class="status"><i class="dot"></i>Running</div></div><span class="switch"></span></div>
          <hr>
          <div class="item"><span>Settings…</span><span class="key">⌘,</span></div>
          <div class="item"><span>Check for Updates…</span></div>
          <hr>
          <div class="item"><span>Quit Aria</span><span class="key">⌘Q</span></div>
        </div></div>
      </div>`;
    }
  }
  customElements.define("aria-menu", AriaMenu);

  // ---------------------------------------------------------------- settings
  // The Settings window, from Settings/SettingsPane.swift and its Panes/:
  // General open, or Terminal under Apps for pane="apps".
  const chevron = (d, off) => `<span${off ? ' class="off"' : ""}><svg viewBox="0 0 9 14" aria-hidden="true"><path ${S} d="${d}"/></svg></span>`;
  const SETTINGS_CSS = `
    :host { display: block; margin: 1.6em 0; }
    .win { display: grid; grid-template-columns: 200px 1fr; max-width: 700px; margin: 0 auto; border-radius: 12px; overflow: hidden;
      color: #ecebe7; font: 13px/1.3 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; -webkit-font-smoothing: antialiased;
      box-shadow: 0 18px 50px rgba(0,0,0,.35), inset 0 0 0 .5px rgba(236,235,231,.18); }
    .side { background: #18181a; padding: 12px 10px 14px; border-right: .5px solid rgba(236,235,231,.1); }
    .lights { display: flex; gap: 8px; padding: 2px 4px 14px; }
    .lights i { width: 12px; height: 12px; }
    ${LIGHTS_CSS}
    .search { display: flex; align-items: center; gap: 6px; height: 26px; padding: 0 8px; border-radius: 7px;
      background: rgba(236,235,231,.08); color: rgba(236,235,231,.45); }
    .search svg { width: 13px; height: 13px; }
    .card { display: flex; align-items: center; gap: 9px; padding: 14px 6px 8px; }
    .app { display: grid; place-items: center; width: 30px; height: 30px; border-radius: 8px;
      background: linear-gradient(160deg, #2c2c30, #0e0e0f); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.2); }
    .app aria-menubar-icon { width: 18px; height: 18px; color: #ecebe7; }
    .name { font-weight: 600; }
    .status { display: flex; align-items: center; gap: 5px; font-size: 11.5px; color: rgba(236,235,231,.6); }
    .dot { width: 7px; height: 7px; border-radius: 50%; background: #34c759; }
    .group { padding: 6px 0; }
    .group + .group { border-top: .5px solid rgba(236,235,231,.08); }
    .row { display: flex; align-items: center; gap: 8px; height: 26px; padding: 0 8px; border-radius: 6px; }
    .row svg { width: 15px; height: 15px; color: rgba(236,235,231,.6); }
    .row.on { background: #4986d4; color: #fff; }
    .row.on svg { color: #fff; }
    .detail { background: #0e0e0f; padding: 16px 22px 20px; }
    h4 { margin: 14px 4px 6px; font-size: 11.5px; font-weight: 600; color: rgba(236,235,231,.55); }
    .form { border-radius: 9px; background: rgba(236,235,231,.05); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.1); }
    .form + .form { margin-top: 10px; }
    .item { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 9px 12px; }
    .item + .item { border-top: .5px solid rgba(236,235,231,.09); }
    .sub { font-size: 11.5px; color: rgba(236,235,231,.5); margin-top: 2px; }
    .value { color: rgba(236,235,231,.55); white-space: nowrap; }
    .switch { flex: none; width: 26px; height: 15px; border-radius: 8px; background: rgba(236,235,231,.22); position: relative; }
    .switch::after { content: ""; position: absolute; left: 1.5px; top: 1.5px; width: 12px; height: 12px; border-radius: 50%; background: #fff; }
    .switch.on { background: #4986d4; }
    .switch.on::after { left: auto; right: 1.5px; }
    .nav { display: flex; gap: 14px; height: 18px; margin: -4px 0 10px; color: rgba(236,235,231,.75); }
    .nav svg { width: 9px; height: 14px; }
    .nav .off { opacity: .3; }
    .page { display: flex; align-items: center; gap: 10px; padding: 9px 12px; margin-bottom: 10px; }
    .page b { flex: 1; font-weight: 600; }
    .appicon { width: 32px; height: 32px; border-radius: 8px; background: linear-gradient(160deg, #3a3a3e, #111); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.25);
      display: grid; place-items: center; font: 600 11px ui-monospace, SFMono-Regular, Menlo, monospace; color: #ecebe7; }
    .pick { color: rgba(236,235,231,.55); white-space: nowrap; }
    @media (max-width: 560px) {
      .win { grid-template-columns: 1fr; }
      .side { border-right: 0; border-bottom: .5px solid rgba(236,235,231,.1); }
      .groups { display: grid; grid-template-columns: 1fr 1fr; column-gap: 6px; }
      .group, .group + .group { padding: 0; border-top: 0; display: contents; }
      .detail { padding: 14px 14px 18px; }
    }`;
  class AriaSettings extends HTMLElement {
    connectedCallback() {
      const apps = this.getAttribute("pane") === "apps";
      const open = apps ? "Apps" : "General";
      const pane = (name, glyph) =>
        `<div class="row${name === open ? " on" : ""}"><svg viewBox="0 0 16 16" aria-hidden="true">${PANE_ICON[glyph]}</svg>${name}</div>`;
      const picker = `<svg viewBox="0 0 8 12" width="7" height="10" aria-hidden="true" style="margin-left:6px;vertical-align:-1px"><path ${P} d="M1.5 4.5 4 2l2.5 2.5M1.5 7.5 4 10l2.5-2.5"/></svg>`;
      const toggle = (title, on, sub) =>
        `<div class="item"><div>${title}${sub ? `<div class="sub">${sub}</div>` : ""}</div><span class="switch${on ? " on" : ""}"></span></div>`;
      this.attachShadow({ mode: "open" }).innerHTML = `<style>${SETTINGS_CSS}</style>
      <div class="win" role="img" aria-label="${apps
        ? "The Settings window with Terminal open under Apps. Aria in Terminal is on. Output is Insert, then press Return. Deliver is While speaking, the default. Offer to transcribe calls is on."
        : "The Settings window. The sidebar has Search, then General, Recognition, Dictation, Shortcuts, Prompts, Apps, Privacy, Phone, and About. General is open."}">
        <div class="side">
          ${LIGHTS}
          <div class="search"><svg viewBox="0 0 16 16" aria-hidden="true">${ICON.search}</svg>Search</div>
          <div class="card"><span class="app"><aria-menubar-icon state="ready"></aria-menubar-icon></span>
            <div><div class="name">Aria</div><div class="status"><i class="dot"></i>Running</div></div></div>
          <div class="groups">${SETTINGS_GROUPS.map((g) => `<div class="group">${g.map(([n, i]) => pane(n, i)).join("")}</div>`).join("")}</div>
        </div>
        <div class="detail">
          <div class="nav">${chevron("M7 1.5 1.8 7 7 12.5", !apps)}${chevron("M2 1.5 7.2 7 2 12.5", true)}</div>${apps ? `
          <div class="page form"><span class="appicon">&gt;_</span><b>Terminal</b><span class="switch on"></span></div>
          <div class="form">
            <div class="item"><div>Output</div><span class="pick">Insert, then press Return${picker}</span></div>
            <div class="item"><div>Deliver</div><span class="pick">While speaking (Default)${picker}</span></div>
          </div>
          <div class="form">${toggle("Offer to transcribe calls", true)}</div>` : `
          <h4>Startup</h4>
          <div class="form">${toggle("Open at login", true)}</div>
          <div class="form" style="margin-top:10px"><div class="item"><div>Assistant</div><span class="value">Claude Code ›</span></div></div>
          <h4>On Screen</h4>
          <div class="form">
            ${toggle("Show status pill", true)}
            ${toggle("Glass status pill and search bar", true, "What’s behind them shows through.")}
            ${toggle("Show inline preview", true, "Words Aria hasn’t typed yet appear faintly at the cursor.")}
            ${toggle("Show captions", false, "What Aria hears appears in a panel while you speak.")}
          </div>`}
        </div>
      </div>`;
    }
  }
  customElements.define("aria-settings", AriaSettings);

  // ------------------------------------------------------- system settings
  // System Settings > Privacy & Security > Device Control and Data Access on
  // macOS 27. Sizes come from its accessibility frames, in points.
  const SYS_CSS = `
    :host { display: block; margin: 1.6em 0; }
    .win { position: relative; display: grid; grid-template-columns: 232px 1fr; grid-template-rows: 52px auto; max-width: 740px; margin: 0 auto;
      border-radius: 16px; overflow: hidden; background: #1e1e20; color: #ecebe7;
      font: 13px/1.25 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; -webkit-font-smoothing: antialiased;
      box-shadow: 0 18px 50px rgba(0,0,0,.35), inset 0 0 0 .5px rgba(236,235,231,.18); }
    .side { grid-row: 1 / 3; margin: 6px 0 6px 6px; border-radius: 12px; background: rgba(236,235,231,.06);
      box-shadow: inset 0 0 0 .5px rgba(236,235,231,.1); padding: 0 4px 10px; position: relative; }
    .lights { position: absolute; top: 13px; left: 12px; display: flex; gap: 9px; }
    .lights i { width: 14px; height: 14px; }
    ${LIGHTS_CSS}
    .search { margin: 55px 0 9px; display: flex; align-items: center; gap: 6px; height: 28px; padding: 0 8px; border-radius: 8px;
      background: rgba(236,235,231,.08); color: rgba(236,235,231,.45); }
    .search svg { width: 13px; height: 13px; }
    .row { display: flex; align-items: center; gap: 8px; height: 32px; padding: 0 7px; border-radius: 8px; white-space: nowrap; overflow: hidden; }
    .row.on { background: #4986d4; color: #fff; }
    .account { height: 46px; }
    .avatar { width: 30px; height: 30px; border-radius: 50%; background: rgba(236,235,231,.25); flex: none; }
    .account small { display: block; font-size: 11px; color: rgba(236,235,231,.55); }
    .gap { height: 13px; }
    .tile { width: 22px; height: 22px; border-radius: 6px; flex: none; display: grid; place-items: center; }
    .tile svg { width: 13px; height: 13px; color: #fff; }
    .bar { display: flex; align-items: center; gap: 4px; padding-left: 8px; }
    .nav { display: flex; height: 36px; border-radius: 18px; background: rgba(236,235,231,.08); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.12); }
    .nav span { display: grid; place-items: center; width: 36px; color: rgba(236,235,231,.8); }
    .nav span.off { color: rgba(236,235,231,.3); }
    .nav svg { width: 9px; height: 14px; }
    .title { margin-left: 4px; font-size: 15px; font-weight: 700; }
    .detail { padding: 12px 20px 24px; }
    .card { border-radius: 12px; background: rgba(236,235,231,.05); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.1); padding-bottom: 8px; }
    .item { display: flex; align-items: center; justify-content: space-between; height: 40px; padding: 0 10px 0 8px; }
    .item + .item { box-shadow: inset 0 .5px rgba(236,235,231,.09); }
    .who { display: flex; align-items: center; gap: 8px; }
    .app { display: grid; place-items: center; width: 24px; height: 24px; border-radius: 6px;
      background: linear-gradient(160deg, #2c2c30, #0e0e0f); box-shadow: inset 0 0 0 .5px rgba(236,235,231,.25); }
    .app aria-menubar-icon { width: 14px; height: 14px; color: #ecebe7; }
    .app.term { font: 600 8px ui-monospace, SFMono-Regular, Menlo, monospace; }
    .switch { flex: none; width: 36px; height: 16px; border-radius: 8px; background: rgba(236,235,231,.22); position: relative; }
    .switch::after { content: ""; position: absolute; left: 2px; top: 2px; width: 20px; height: 12px; border-radius: 6px; background: #fff; }
    .switch.on { background: #4986d4; }
    .switch.on::after { left: auto; right: 2px; }
    .tools { display: flex; align-items: center; gap: 12px; height: 24px; padding-left: 4px; color: rgba(236,235,231,.85); font-size: 17px; }
    .tools span { display: grid; place-items: center; width: 22px; height: 22px; border-radius: 50%; }
    .tools .mark { box-shadow: 0 0 0 2px #4986d4; }
    .tools .dim { color: rgba(236,235,231,.3); }
    @media (max-width: 560px) {
      .win { grid-template-columns: 1fr; grid-template-rows: auto 52px auto; }
      .side { grid-row: auto; margin: 6px 6px 0; }
      .groups { display: grid; grid-template-columns: 1fr 1fr; column-gap: 4px; font-size: 12px; }
      .groups .gap, .groups .account { display: none; }
      .detail { padding: 8px 10px 18px; }
    }`;
  const T = 'fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"';
  const SYS_GLYPH = {
    wifi: `<path ${T} d="M2.2 6.4a8.2 8.2 0 0 1 11.6 0M4.4 8.8a5 5 0 0 1 7.2 0M6.6 11.2a1.9 1.9 0 0 1 2.8 0"/>`,
    bluetooth: `<path ${T} d="M5 4.6l6 5.2-3 2.6V3.6l3 2.6-6 5.2"/>`,
    globe: `<circle ${T} cx="8" cy="8" r="5.6"/><path ${T} d="M2.4 8h11.2M8 2.4c-2.6 3-2.6 8.2 0 11.2M8 2.4c2.6 3 2.6 8.2 0 11.2"/>`,
    gear: PANE_ICON.gear,
    person: `<circle ${T} cx="8" cy="3.6" r="1.4"/><path ${T} d="M3.4 6.2h9.2M8 6.2v3.4l-2.2 4.2M8 9.6l2.2 4.2"/>`,
    halfCircle: `<circle ${T} cx="8" cy="8" r="5.4"/><path fill="currentColor" d="M8 2.6a5.4 5.4 0 0 1 0 10.8z"/>`,
    hand: PANE_ICON.hand,
    dock: `<rect ${T} x="2.2" y="3" width="11.6" height="10" rx="1.6"/><path ${T} d="M4.6 10.6h6.8"/>`,
  };
  const SYS_PANES = [
    [["Wi‑Fi", "#2f7cf6", "wifi"], ["Bluetooth", "#2f7cf6", "bluetooth"], ["Network", "#2f7cf6", "globe"]],
    [["General", "#8e8e93", "gear"], ["Accessibility", "#2f7cf6", "person"], ["Appearance", "#3a3a3c", "halfCircle"],
      ["Privacy & Security", "#2f7cf6", "hand", true], ["Desktop & Dock", "#3a3a3c", "dock"]],
  ];
  class AriaSystemSettings extends HTMLElement {
    connectedCallback() {
      const pane = ([name, color, glyph, on]) =>
        `<div class="row${on ? " on" : ""}"><span class="tile" style="background:${color}"><svg viewBox="0 0 16 16" aria-hidden="true">${SYS_GLYPH[glyph]}</svg></span>${esc(name)}</div>`;
      this.attachShadow({ mode: "open" }).innerHTML = `<style>${SYS_CSS}</style>
      <div class="win" role="img" aria-label="System Settings with Privacy & Security selected and Device Control and Data Access open. Aria is in the list with its switch on. Below the list are the + and − buttons.">
        <div class="side">
          ${LIGHTS}
          <div class="search"><svg viewBox="0 0 16 16" aria-hidden="true">${ICON.search}</svg>Search</div>
          <div class="groups">
            <div class="row account"><span class="avatar"></span><span>Your Name<small>Apple Account</small></span></div>
            ${SYS_PANES.map((g) => `<div class="gap"></div>${g.map(pane).join("")}`).join("")}
          </div>
        </div>
        <div class="bar"><div class="nav">${chevron("M7 1.5 1.8 7 7 12.5")}${chevron("M2 1.5 7.2 7 2 12.5", true)}</div><span class="title">Device Control and Data Access</span></div>
        <div class="detail">
          <div class="card">
            <div class="item"><span class="who"><span class="app"><aria-menubar-icon state="ready"></aria-menubar-icon></span>Aria</span><span class="switch on"></span></div>
            <div class="item"><span class="who"><span class="app term">&gt;_</span>Terminal</span><span class="switch"></span></div>
            <div class="tools"><span class="mark">+</span><span class="dim">−</span></div>
          </div>
        </div>
      </div>`;
    }
  }
  customElements.define("aria-system-settings", AriaSystemSettings);
})();
