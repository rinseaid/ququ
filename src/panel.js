// QuQu merge train panel for Forgejo's pull request list and pull request pages. One script tag
// covers every repository: <script src="/ququ/panel.js" defer></script>
(() => {
  const base = new URL(document.currentScript.src).pathname.replace(/\/ququ\/panel\.js$/, "");
  if (!location.pathname.startsWith(base + "/")) return;
  const page = location.pathname.slice(base.length).match(/^\/([^/]+)\/([^/]+)\/pulls(?:\/(\d+))?/);
  if (!page) return;
  const [, owner, repo, number] = page;

  const LABELS = {
    building: "Coupling carriage",
    testing: "On the test track",
    passed: "Cleared the signal",
    failed: "Off the rails",
    queued: "On the platform",
  };
  const COLORS = {
    passed: "var(--color-green)",
    failed: "var(--color-red)",
    testing: "var(--color-blue, #2185d0)",
    building: "var(--color-orange, var(--color-yellow))",
    queued: "var(--color-text-light-2)",
    idle: "var(--color-text-light-2)",
  };
  let panel, last;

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
        "#ququ-status-panel { margin: 0 0 14px 0; border: 1px solid var(--color-secondary); border-radius: var(--border-radius, 4px); background: var(--color-box-body, var(--color-body)); overflow: hidden; font-size: 13px; }",
        "#ququ-status-panel .ququ-header { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 8px 12px; background: var(--color-box-header); border-bottom: 1px solid var(--color-secondary); }",
        "#ququ-status-panel .ququ-title { display: inline-flex; align-items: center; gap: 6px; font-weight: 600; color: var(--color-text); }",
        "#ququ-status-panel .ququ-sub { font-size: 12px; font-family: var(--fonts-monospace, monospace); color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-branch { padding: 6px 12px; font-size: 12px; font-family: var(--fonts-monospace, monospace); color: var(--color-text-light-2); background: var(--color-box-header); border-top: 1px solid var(--color-secondary); border-bottom: 1px solid var(--color-secondary); }",
        "#ququ-status-panel .ququ-track { display: flex; align-items: center; flex-wrap: wrap; gap: 4px; padding: 10px 12px 11px 12px; background-color: var(--color-box-body, var(--color-body)); border-bottom: 1px solid var(--color-secondary); font-family: var(--fonts-monospace, monospace); font-size: 12px; }",
        "#ququ-status-panel .ququ-track.ququ-moving { background-image: repeating-linear-gradient(90deg, var(--color-secondary) 0 10px, transparent 10px 18px); background-size: 18px 2px; background-repeat: repeat-x; background-position: 0 100%; animation: ququ-rails 0.5s linear infinite; }",
        "#ququ-status-panel .ququ-dest { padding: 2px 6px; border-radius: 3px; background: var(--color-box-header); border: 1px solid var(--color-secondary); color: var(--color-text); font-weight: 600; }",
        "#ququ-status-panel .ququ-coupler { color: var(--color-text-light-3, var(--color-text-light-2)); user-select: none; }",
        "#ququ-status-panel .ququ-loco { position: relative; display: inline-flex; align-items: center; padding: 2px 6px; border-radius: 3px; background: var(--color-box-header); border: 1px solid var(--color-secondary); color: var(--color-text); }",
        "#ququ-status-panel .ququ-moving .ququ-loco { animation: ququ-chug 0.55s ease-in-out infinite; }",
        "#ququ-status-panel .ququ-puff { position: absolute; top: -3px; left: 5px; width: 5px; height: 5px; border-radius: 50%; background: var(--color-text-light-2); opacity: 0; pointer-events: none; }",
        "#ququ-status-panel .ququ-moving .ququ-puff { animation: ququ-steam 1.3s ease-out infinite; }",
        "#ququ-status-panel .ququ-moving .ququ-puff-2 { animation-delay: 0.65s; }",
        "#ququ-status-panel .ququ-car { display: inline-flex; align-items: center; gap: 5px; padding: 2px 7px; border-radius: 3px; border: 1px solid var(--color-secondary); background: var(--color-box-body, var(--color-body)); color: var(--color-text); text-decoration: none; }",
        "#ququ-status-panel .ququ-car:hover { text-decoration: underline; }",
        "#ququ-status-panel .ququ-moving .ququ-car-coupled { animation: ququ-chug 0.55s ease-in-out infinite; }",
        "#ququ-status-panel .ququ-car-queued { border-style: dashed; color: var(--color-text-light-2); }",
        "#ququ-status-panel .ququ-car-failed { border-color: var(--color-red); transform: rotate(-3deg); animation: none !important; }",
        "#ququ-status-panel .ququ-car-current { border-color: var(--color-primary); font-weight: 600; }",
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

  const consistBar = (train) => {
    const moving =
      !train.halted && train.items.some((i) => i.status === "testing" || i.status === "building");
    const track = el("div", "", moving ? "ququ-track ququ-moving" : "ququ-track");
    track.setAttribute("aria-label", "Train consist");
    track.append(el("span", train.branch, "ququ-dest"));
    track.append(el("span", "◂", "ququ-coupler"));
    const loco = el("span", "🚂", "ququ-loco");
    loco.title = "QuQu locomotive";
    const puff1 = el("span", "", "ququ-puff");
    const puff2 = el("span", "", "ququ-puff ququ-puff-2");
    puff1.setAttribute("aria-hidden", "true");
    puff2.setAttribute("aria-hidden", "true");
    loco.append(puff1, puff2);
    track.append(loco);
    let idx = 0;
    for (const item of train.items) {
      const coupled = Boolean(item.position);
      track.append(el("span", coupled ? "═" : "··", "ququ-coupler"));
      const cls = [
        "ququ-car",
        coupled ? "ququ-car-coupled" : "ququ-car-queued",
        item.status === "failed" ? "ququ-car-failed" : "",
        String(item.pull_request) === number ? "ququ-car-current" : "",
      ]
        .filter(Boolean)
        .join(" ");
      const car = el("a", "", cls);
      if (coupled && moving) car.style.animationDelay = `${++idx * 70}ms`;
      car.href = `${base}/${owner}/${repo}/pulls/${item.pull_request}`;
      car.title = item.title ? `#${item.pull_request}: ${item.title}` : `#${item.pull_request}`;
      const color = COLORS[item.status] || "var(--color-primary)";
      car.append(dotEl(color, item.status === "testing"), el("span", `#${item.pull_request}`));
      track.append(car);
    }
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
    const status = el("span", LABELS[item.status] || item.status, "ququ-status");
    status.style.color = color;
    left.append(status);
    line.append(left);

    const meta = el("div", "", "ququ-meta");
    meta.append(el("span", item.position ? `🚃 Car ${item.position}` : "🎫 Platform"));
    line.append(meta);
    return line;
  };

  const render = (data) => {
    const header = el("div", "", "ququ-header");
    header.append(el("span", "🚂 QuQu Merge Train", "ququ-title"));
    const sub = data.trains.length === 1 ? `Platform · ${data.trains[0].branch}` : "QuQu Line";
    header.append(el("span", sub, "ququ-sub"));

    const body = el("div");
    for (const train of data.trains) {
      if (data.trains.length > 1) body.append(el("div", `Line: ${train.branch}`, "ququ-branch"));
      if (train.halted) body.append(statusRow(COLORS.failed, "Red signal", train.halted));
      else if (train.failing) body.append(statusRow(COLORS.building, "Leaves on the line", "Last pass failed; timetable may be stale"));
      if (!train.items.length) {
        body.append(statusRow(COLORS.idle, "In the shed", "Platform's empty. Polishing the buffers."));
      } else {
        body.append(consistBar(train), ...train.items.map(row));
      }
    }
    panel.replaceChildren(header, body);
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
    if (panel && text !== last) {
      last = text;
      render(JSON.parse(text));
    }
  };

  document.addEventListener("visibilitychange", refresh);
  setInterval(refresh, 5000);
  refresh();
})();
