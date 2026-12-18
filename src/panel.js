// QuQu merge train panel for Forgejo's pull request list and pull request pages. One script tag
// covers every repository: <script src="/ququ/panel.js" defer></script>
(() => {
  const base = new URL(document.currentScript.src).pathname.replace(/\/ququ\/panel\.js$/, "");
  if (!location.pathname.startsWith(base + "/")) return;
  const page = location.pathname.slice(base.length).match(/^\/([^/]+)\/([^/]+)\/pulls(?:\/(\d+))?/);
  if (!page) return;
  const [, owner, repo, number] = page;

  const SAYINGS = {
    idle: [
      "Platform's empty. Polishing the buffers.",
      "No passengers. The Fat Controller checks his pocket watch.",
      "All quiet on the line. Steam up, ready to roll.",
      "Quiet as Thomas's shed on a Sunday.",
      "Loco-motivation: maximum. Pull requests: zero.",
      "Still on track. Assign ququ to board.",
    ],
    building: ["Coupling carriage", "Shunting into formation", "Getting up steam"],
    testing: ["On the test track", "Chuffing along", "Full steam ahead", "Gordon would call this slow"],
    passed: ["Cleared the signal", "Green board", "A Really Useful Engine"],
    failed: ["Off the rails", "Confusion and delay", "Put off at the next station"],
    queued: ["On the platform", "Waiting for a green ticket", "Next departure"],
    arriving: [
      "Now arriving at main. Mind the gap.",
      "Right on schedule. Absolutely chuffed.",
      "All change at main. Thank you for travelling with QuQu.",
    ],
  };
  const WHISTLES = ["choo choo!", "toot toot!", "all aboard!", "mind the gap!", "full steam ahead!"];
  const COLORS = {
    passed: "var(--color-green)",
    failed: "var(--color-red)",
    testing: "var(--color-blue, #2185d0)",
    building: "var(--color-orange, var(--color-yellow))",
    queued: "var(--color-text-light-2)",
    idle: "var(--color-text-light-2)",
  };
  const LATE_MS = 5 * 60 * 1000;
  const ARRIVE_MS = 7000;

  let panel, last, lastData;
  let whistleIdx = 0;
  let idleIdx = Math.floor(Math.random() * SAYINGS.idle.length);
  let lastIdleRotate = Date.now();
  const prevByBranch = new Map();
  const firstSeen = new Map();
  const arrivingByBranch = new Map();
  let arrivalTimer = null;

  const pick = (pool, seed) => pool[Math.abs(seed) % pool.length];

  const carriageIcon = (title) => {
    const t = String(title || "").trim().toLowerCase();
    const m = t.match(/^([a-z]+)(?:\(([^)]+)\))?!?:/);
    if (!m) return "🚃";
    const [, type, scope = ""] = m;
    if (type === "chore" && /(deps|renovate|bump)/.test(scope)) return "📦";
    if (type === "build" || type === "deps") return "📦";
    if (type === "fix") return "🔧";
    if (type === "feat") return "🚃";
    if (type === "docs") return "📬";
    if (type === "perf") return "⚡";
    if (type === "refactor") return "🔩";
    if (type === "test") return "🧪";
    if (type === "ci") return "🚦";
    if (type === "style") return "🎨";
    if (type === "revert") return "↩️";
    if (type === "security" || type === "sec") return "🛡️";
    if (type === "ops" || type === "infra") return "🏗️";
    if (type === "chore") return "🧳";
    return "🚃";
  };

  const el = (tag, text, className) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (className) node.className = className;
    return node;
  };

  const ensureStyles = () => {
    if (document.getElementById("ququ-panel-style")) return;
    const style = el(
      "style",
      [
        "@keyframes ququ-signal { 0% { box-shadow: 0 0 0 0 color-mix(in srgb, currentColor 55%, transparent); } 70% { box-shadow: 0 0 0 6px transparent; } 100% { box-shadow: 0 0 0 0 transparent; } }",
        "@keyframes ququ-rails { from { background-position: 0 100%; } to { background-position: 18px 100%; } }",
        "@keyframes ququ-chug { 0%, 100% { transform: translateY(0) rotate(0deg); } 35% { transform: translateY(-1.5px) rotate(-1.5deg); } 70% { transform: translateY(0.5px) rotate(0.6deg); } }",
        "@keyframes ququ-steam { 0% { opacity: 0; transform: translate(0, 0) scale(0.5); } 25% { opacity: 0.7; } 100% { opacity: 0; transform: translate(11px, -11px) scale(2); } }",
        "@keyframes ququ-bubble-pop { 0% { opacity: 0; transform: translate(-50%, 4px) scale(0.85); } 15% { opacity: 1; transform: translate(-50%, 0) scale(1); } 80% { opacity: 1; transform: translate(-50%, -2px) scale(1); } 100% { opacity: 0; transform: translate(-50%, -8px) scale(0.95); } }",
        "@keyframes ququ-arrive { 0% { transform: translateX(28px); opacity: 0.4; } 45% { transform: translateX(0); opacity: 1; } 100% { transform: translateX(0); opacity: 1; } }",
        "@keyframes ququ-disembark { 0% { opacity: 0; transform: translate(0, 0); } 25% { opacity: 1; transform: translate(-4px, -3px); } 100% { opacity: 0; transform: translate(-18px, -1px); } }",
        "#ququ-status-panel { margin: 0 0 14px 0; border: 1px solid var(--color-secondary); border-radius: var(--border-radius, 4px); background: var(--color-box-body, var(--color-body)); overflow: visible; font-size: 13px; }",
        "#ququ-status-panel .ququ-header { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 8px 12px; background: var(--color-box-header); border-bottom: 1px solid var(--color-secondary); border-radius: var(--border-radius, 4px) var(--border-radius, 4px) 0 0; }",
        "#ququ-status-panel .ququ-title { display: inline-flex; align-items: center; gap: 6px; font-weight: 600; color: var(--color-text); }",
        "#ququ-status-panel .ququ-header-right { display: inline-flex; align-items: center; gap: 8px; }",
        "#ququ-status-panel .ququ-sub { font-size: 12px; font-family: var(--fonts-monospace, monospace); color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-aspect { display: inline-flex; align-items: center; gap: 3px; padding: 2px 5px; border-radius: 999px; background: var(--color-body); border: 1px solid var(--color-secondary); }",
        "#ququ-status-panel .ququ-lamp { width: 6px; height: 6px; border-radius: 50%; background: var(--color-secondary); opacity: 0.45; }",
        "#ququ-status-panel .ququ-lamp-red { background: var(--color-red); opacity: 1; box-shadow: 0 0 4px var(--color-red); }",
        "#ququ-status-panel .ququ-lamp-amber { background: var(--color-orange, var(--color-yellow)); opacity: 1; box-shadow: 0 0 4px var(--color-orange, var(--color-yellow)); }",
        "#ququ-status-panel .ququ-lamp-green { background: var(--color-green); opacity: 1; box-shadow: 0 0 4px var(--color-green); }",
        "#ququ-status-panel .ququ-branch { padding: 6px 12px; font-size: 12px; font-family: var(--fonts-monospace, monospace); color: var(--color-text-light-2); background: var(--color-box-header); border-top: 1px solid var(--color-secondary); border-bottom: 1px solid var(--color-secondary); }",
        "#ququ-status-panel .ququ-track { display: flex; align-items: center; flex-wrap: wrap; gap: 4px; padding: 10px 12px 11px 12px; background-color: var(--color-box-body, var(--color-body)); border-bottom: 1px solid var(--color-secondary); font-family: var(--fonts-monospace, monospace); font-size: 12px; }",
        "#ququ-status-panel .ququ-track.ququ-moving { background-image: repeating-linear-gradient(90deg, var(--color-secondary) 0 10px, transparent 10px 18px); background-size: 18px 2px; background-repeat: repeat-x; background-position: 0 100%; animation: ququ-rails 0.5s linear infinite; }",
        "#ququ-status-panel .ququ-dest { padding: 2px 6px; border-radius: 3px; background: var(--color-box-header); border: 1px solid var(--color-secondary); color: var(--color-text); font-weight: 600; }",
        "#ququ-status-panel .ququ-dest-arrived { border-color: var(--color-green); color: var(--color-green); }",
        "#ququ-status-panel .ququ-coupler { color: var(--color-text-light-3, var(--color-text-light-2)); user-select: none; }",
        "#ququ-status-panel .ququ-loco { position: relative; display: inline-flex; align-items: center; padding: 2px 6px; border-radius: 3px; background: var(--color-box-header); border: 1px solid var(--color-secondary); color: var(--color-text); cursor: pointer; font: inherit; line-height: inherit; }",
        "#ququ-status-panel .ququ-moving .ququ-loco { animation: ququ-chug 0.55s ease-in-out infinite; }",
        "#ququ-status-panel .ququ-arriving-train { display: inline-flex; align-items: center; gap: 4px; animation: ququ-arrive 1.4s ease-out forwards; }",
        "#ququ-status-panel .ququ-pax { display: inline-flex; align-items: center; gap: 2px; }",
        "#ququ-status-panel .ququ-walker { display: inline-block; font-size: 11px; animation: ququ-disembark 2.4s ease-out infinite; }",
        "#ququ-status-panel .ququ-walker-2 { animation-delay: 0.45s; }",
        "#ququ-status-panel .ququ-walker-3 { animation-delay: 0.9s; }",
        "#ququ-status-panel .ququ-puff { position: absolute; top: -3px; left: 5px; width: 5px; height: 5px; border-radius: 50%; background: var(--color-text-light-2); opacity: 0; pointer-events: none; }",
        "#ququ-status-panel .ququ-moving .ququ-puff { animation: ququ-steam 1.3s ease-out infinite; }",
        "#ququ-status-panel .ququ-moving .ququ-puff-2 { animation-delay: 0.65s; }",
        "#ququ-status-panel .ququ-bubble { position: absolute; bottom: calc(100% + 7px); left: 50%; transform: translateX(-50%); white-space: nowrap; padding: 2px 7px; border-radius: 10px; background: var(--color-box-header); border: 1px solid var(--color-secondary); color: var(--color-text); font-size: 11px; font-weight: 600; box-shadow: 0 2px 6px rgba(0, 0, 0, 0.14); pointer-events: none; z-index: 10; animation: ququ-bubble-pop 2.1s ease-out forwards; }",
        "#ququ-status-panel .ququ-bubble::after { content: \"\"; position: absolute; top: 100%; left: 50%; margin-left: -4px; border: 4px solid transparent; border-top-color: var(--color-secondary); }",
        "#ququ-status-panel .ququ-car { position: relative; display: inline-flex; align-items: center; gap: 5px; padding: 2px 7px; border-radius: 3px; border: 1px solid var(--color-secondary); background: var(--color-box-body, var(--color-body)); color: var(--color-text); text-decoration: none; }",
        "#ququ-status-panel .ququ-car:hover { text-decoration: underline; }",
        "#ququ-status-panel .ququ-moving .ququ-car-coupled { animation: ququ-chug 0.55s ease-in-out infinite; }",
        "#ququ-status-panel .ququ-car-queued { border-style: dashed; color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-car-passed { border-color: var(--color-green); }",
        "#ququ-status-panel .ququ-car-failed { border-color: var(--color-red); transform: rotate(-3deg); animation: none !important; }",
        "#ququ-status-panel .ququ-car-current { border-color: var(--color-primary); font-weight: 600; }",
        "#ququ-status-panel .ququ-tail-lamp { width: 5px; height: 5px; border-radius: 50%; background: var(--color-red); box-shadow: 0 0 4px var(--color-red); margin-left: 1px; }",
        "#ququ-status-panel .ququ-row { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 6px 12px; padding: 9px 12px; }",
        "#ququ-status-panel .ququ-row + .ququ-row { border-top: 1px solid var(--color-secondary); }",
        "#ququ-status-panel .ququ-row-current { background: var(--color-hover, rgba(127, 127, 127, 0.06)); }",
        "#ququ-status-panel .ququ-left { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; min-width: 0; }",
        "#ququ-status-panel .ququ-dot { width: 8px; height: 8px; border-radius: 50%; flex: none; }",
        "#ququ-status-panel .ququ-dot-pulse { animation: ququ-signal 1.6s ease-out infinite; }",
        "#ququ-status-panel .ququ-pr { font-family: var(--fonts-monospace, monospace); font-weight: 600; color: var(--color-text); text-decoration: none; }",
        "#ququ-status-panel .ququ-pr:hover { text-decoration: underline; }",
        "#ququ-status-panel .ququ-item-title { color: var(--color-text); }",
        "#ququ-status-panel .ququ-sep { color: var(--color-text-light-3, var(--color-text-light-2)); }",
        "#ququ-status-panel .ququ-status { font-weight: 500; }",
        "#ququ-status-panel .ququ-note { color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-meta { display: flex; align-items: center; gap: 8px; margin-left: auto; font-size: 12px; font-family: var(--fonts-monospace, monospace); color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-late { color: var(--color-orange, var(--color-yellow)); }",
        "@media (prefers-reduced-motion: reduce) { #ququ-status-panel * { animation: none !important; } }",
      ].join("\n")
    );
    style.id = "ququ-panel-style";
    document.head.append(style);
  };

  const mount = () => {
    if (panel) return;
    ensureStyles();
    panel = el("section");
    panel.id = "ququ-status-panel";
    panel.setAttribute("role", "status");
    panel.setAttribute("aria-label", "QuQu merge train");
    if (number) {
      // Mount as a sibling before .ui.timeline so Forgejo's timeline rail does not draw beside it.
      const timeline = document.querySelector(".ui.timeline");
      if (timeline && timeline.parentNode) {
        timeline.before(panel);
        return;
      }
      const fallback =
        document.querySelector(".issue-content-left") ||
        document.querySelector(".issue-content") ||
        document.querySelector('[role="main"]');
      if (fallback) {
        fallback.prepend(panel);
        return;
      }
    } else {
      const list = document.querySelector(".list-header");
      if (list) {
        list.before(panel);
        return;
      }
    }
    panel = undefined;
  };

  const dotEl = (color, pulse) => {
    const dot = el("span", "", pulse ? "ququ-dot ququ-dot-pulse" : "ququ-dot");
    dot.style.background = color;
    dot.style.color = color;
    dot.setAttribute("aria-hidden", "true");
    return dot;
  };

  const showWhistle = (loco, forcedText) => {
    const existing = loco.querySelector(".ququ-bubble");
    if (existing) existing.remove();
    const text = forcedText || WHISTLES[whistleIdx++ % WHISTLES.length];
    const bubble = el("span", text, "ququ-bubble");
    bubble.setAttribute("aria-hidden", "true");
    loco.append(bubble);
    setTimeout(() => bubble.remove(), 2200);
  };

  const makeLoco = (autoText) => {
    const loco = el("button", "🚂", "ququ-loco");
    loco.type = "button";
    loco.title = "Click to blow the whistle";
    const puff1 = el("span", "", "ququ-puff");
    const puff2 = el("span", "", "ququ-puff ququ-puff-2");
    puff1.setAttribute("aria-hidden", "true");
    puff2.setAttribute("aria-hidden", "true");
    loco.append(puff1, puff2);
    loco.addEventListener("click", (ev) => {
      ev.preventDefault();
      showWhistle(loco);
    });
    if (autoText) showWhistle(loco, autoText);
    return loco;
  };

  const signalAspect = (data) => {
    const box = el("span", "", "ququ-aspect");
    box.setAttribute("aria-hidden", "true");
    let lit = "none";
    const hasArriving = data.trains.some((t) => arrivingByBranch.has(t.branch));
    if (data.trains.some((t) => t.halted || t.items.some((i) => i.status === "failed"))) lit = "red";
    else if (data.trains.some((t) => t.failing || t.items.some((i) => i.status === "building" || i.status === "testing" || i.status === "queued"))) lit = "amber";
    else if (hasArriving || data.trains.some((t) => t.items.some((i) => i.status === "passed"))) lit = "green";
    box.append(
      el("span", "", lit === "red" ? "ququ-lamp ququ-lamp-red" : "ququ-lamp"),
      el("span", "", lit === "amber" ? "ququ-lamp ququ-lamp-amber" : "ququ-lamp"),
      el("span", "", lit === "green" ? "ququ-lamp ququ-lamp-green" : "ququ-lamp")
    );
    return box;
  };

  const statusRow = (color, label, note) => {
    const line = el("div", "", "ququ-row");
    const left = el("div", "", "ququ-left");
    left.append(dotEl(color, false));
    const status = el("span", label, "ququ-status");
    status.style.color = color;
    left.append(status);
    if (note) {
      left.append(el("span", "·", "ququ-sep"), el("span", note, "ququ-note"));
    }
    line.append(left);
    return line;
  };

  const arrivalBar = (branch, arrival) => {
    const track = el("div", "", "ququ-track");
    track.setAttribute("aria-label", "Train arriving at platform");
    track.append(el("span", branch, "ququ-dest ququ-dest-arrived"));
    const pax = el("span", "", "ququ-pax");
    pax.setAttribute("aria-hidden", "true");
    pax.append(
      el("span", "🚶", "ququ-walker"),
      el("span", "🚶", "ququ-walker ququ-walker-2"),
      el("span", "🚶", "ququ-walker ququ-walker-3")
    );
    track.append(pax);
    const trainEl = el("span", "", "ququ-arriving-train");
    trainEl.append(makeLoco("choo choo!"), el("span", "═", "ququ-coupler"));
    const car = el("a", "", "ququ-car ququ-car-passed");
    car.href = `${base}/${owner}/${repo}/pulls/${arrival.pr}`;
    car.append(dotEl(COLORS.passed, false), el("span", `${carriageIcon(arrival.title)} #${arrival.pr}`));
    trainEl.append(car);
    track.append(trainEl);
    return track;
  };

  const consistBar = (train, autoWhistle) => {
    const moving =
      !train.halted && train.items.some((i) => i.status === "testing" || i.status === "building");
    const track = el("div", "", moving ? "ququ-track ququ-moving" : "ququ-track");
    track.setAttribute("aria-label", "Train consist");
    track.append(el("span", train.branch, "ququ-dest"));
    track.append(el("span", "◂", "ququ-coupler"));
    track.append(makeLoco(autoWhistle));

    let lastCoupledIdx = -1;
    train.items.forEach((item, i) => {
      if (item.position) lastCoupledIdx = i;
    });

    let coupledOrder = 0;
    train.items.forEach((item, i) => {
      const coupled = Boolean(item.position);
      track.append(el("span", coupled ? "═" : "··", "ququ-coupler"));
      const cls = [
        "ququ-car",
        coupled ? "ququ-car-coupled" : "ququ-car-queued",
        item.status === "passed" ? "ququ-car-passed" : "",
        item.status === "failed" ? "ququ-car-failed" : "",
        String(item.pull_request) === number ? "ququ-car-current" : "",
      ]
        .filter(Boolean)
        .join(" ");
      const car = el("a", "", cls);
      if (coupled && moving) car.style.animationDelay = `${++coupledOrder * 70}ms`;
      car.href = `${base}/${owner}/${repo}/pulls/${item.pull_request}`;
      car.title = item.title ? `#${item.pull_request}: ${item.title}` : `#${item.pull_request}`;
      const color = COLORS[item.status] || "var(--color-primary)";
      car.append(dotEl(color, item.status === "testing"), el("span", `${carriageIcon(item.title)} #${item.pull_request}`));
      if (i === lastCoupledIdx) {
        const tail = el("span", "", "ququ-tail-lamp");
        tail.title = "Tail lamp";
        car.append(tail);
      }
      track.append(car);
    });
    return track;
  };

  const row = (item) => {
    const current = String(item.pull_request) === number;
    const line = el("div", "", current ? "ququ-row ququ-row-current" : "ququ-row");
    const color = COLORS[item.status] || "var(--color-primary)";
    const left = el("div", "", "ququ-left");
    left.append(dotEl(color, item.status === "testing"));

    const link = el("a", `#${item.pull_request}`, "ququ-pr");
    link.href = `${base}/${owner}/${repo}/pulls/${item.pull_request}`;
    left.append(link);

    if (item.title) {
      left.append(el("span", item.title, "ququ-item-title"));
    }

    left.append(el("span", "·", "ququ-sep"));
    const pool = SAYINGS[item.status];
    const label = pool ? pick(pool, Number(item.pull_request) || 0) : item.status;
    const status = el("span", label, "ququ-status");
    status.style.color = color;
    left.append(status);
    line.append(left);

    const meta = el("div", "", "ququ-meta");
    if (item.status === "testing" || item.status === "building") {
      const seen = firstSeen.get(item.pull_request) || Date.now();
      const late = Date.now() - seen > LATE_MS;
      meta.append(el("span", late ? "Running late" : "On time", late ? "ququ-late" : ""));
      meta.append(el("span", "·", "ququ-sep"));
    }
    const badge = item.position ? `${carriageIcon(item.title)} Car ${item.position}` : "🎫 Platform";
    meta.append(el("span", badge));
    line.append(meta);
    return line;
  };

  const render = (data, autoWhistleByBranch = new Map()) => {
    const now = Date.now();
    for (const [branch, arrival] of arrivingByBranch.entries()) {
      if (arrival.until <= now) arrivingByBranch.delete(branch);
    }

    const header = el("div", "", "ququ-header");
    header.append(el("span", "🚂 QuQu Merge Train", "ququ-title"));
    const right = el("span", "", "ququ-header-right");
    const sub = data.trains.length === 1 ? `Platform · ${data.trains[0].branch}` : "QuQu Line";
    right.append(el("span", sub, "ququ-sub"), signalAspect(data));
    header.append(right);

    const body = el("div");
    for (const train of data.trains) {
      if (data.trains.length > 1) body.append(el("div", `Line: ${train.branch}`, "ququ-branch"));
      if (train.halted) body.append(statusRow(COLORS.failed, "Red signal", train.halted));
      else if (train.failing) body.append(statusRow(COLORS.building, "Leaves on the line", "Last pass failed; timetable may be stale"));
      const arrival = arrivingByBranch.get(train.branch);
      if (arrival) {
        body.append(
          arrivalBar(train.branch, arrival),
          statusRow(COLORS.passed, `Arrived #${arrival.pr}`, pick(SAYINGS.arriving, arrival.pr))
        );
      }
      if (!train.items.length) {
        if (!arrival) body.append(statusRow(COLORS.idle, "In the shed", SAYINGS.idle[idleIdx % SAYINGS.idle.length]));
      } else {
        body.append(consistBar(train, autoWhistleByBranch.get(train.branch)), ...train.items.map(row));
      }
    }
    panel.replaceChildren(header, body);
  };

  const trackChanges = (data) => {
    const now = Date.now();
    const autoWhistleByBranch = new Map();
    const activeIds = new Set();
    let triggeredArrival = false;

    for (const train of data.trains) {
      const prev = prevByBranch.get(train.branch) || [];
      const curIds = new Set(train.items.map((i) => i.pull_request));
      const prevIds = new Set(prev.map((i) => i.pull_request));

      for (const item of train.items) {
        activeIds.add(item.pull_request);
        if (!firstSeen.has(item.pull_request)) firstSeen.set(item.pull_request, now);
        if (item.position && !prevIds.has(item.pull_request) && prev.length > 0) {
          autoWhistleByBranch.set(train.branch, "all aboard!");
        }
      }

      for (const old of prev) {
        if (!curIds.has(old.pull_request) && (old.status === "passed" || old.position === 1)) {
          arrivingByBranch.set(train.branch, {
            pr: old.pull_request,
            title: old.title,
            until: now + ARRIVE_MS,
          });
          triggeredArrival = true;
          break;
        }
      }
      prevByBranch.set(train.branch, train.items);
    }

    for (const id of Array.from(firstSeen.keys())) {
      if (!activeIds.has(id)) firstSeen.delete(id);
    }

    if (triggeredArrival) {
      if (arrivalTimer) clearTimeout(arrivalTimer);
      arrivalTimer = setTimeout(() => {
        if (lastData) render(lastData);
      }, ARRIVE_MS + 100);
    }
    return autoWhistleByBranch;
  };

  const refresh = async () => {
    if (document.hidden) return;
    let text;
    try {
      const response = await fetch(`${base}/ququ/api/${owner}/${repo}`);
      if (!response.ok) throw new Error(response.status);
      text = await response.text();
    } catch {
      // No train here or no access: show nothing. A panel already up says it is stale.
      if (panel && last !== null) {
        const header = el("div", "", "ququ-header");
        header.append(el("span", "🚂 QuQu Merge Train", "ququ-title"), el("span", "Signal box", "ququ-sub"));
        panel.replaceChildren(header, statusRow(COLORS.idle, "Signal box unreachable", "Merge train status unavailable"));
      }
      last = null;
      return;
    }
    mount();
    const now = Date.now();
    let idleTicked = false;
    if (now - lastIdleRotate >= 30000) {
      lastIdleRotate = now;
      idleIdx = (idleIdx + 1) % SAYINGS.idle.length;
      idleTicked = true;
    }
    if (panel && (text !== last || idleTicked)) {
      const changed = text !== last;
      last = text;
      lastData = JSON.parse(text);
      const whistles = changed ? trackChanges(lastData) : new Map();
      render(lastData, whistles);
    }
  };

  document.addEventListener("visibilitychange", refresh);
  setInterval(refresh, 5000);
  refresh();
})();
