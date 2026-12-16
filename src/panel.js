// QuQu merge train panel for Forgejo's pull request list and pull request pages. One script tag
// covers every repository: <script src="/ququ/panel.js" defer></script>
(() => {
  const base = new URL(document.currentScript.src).pathname.replace(/\/ququ\/panel\.js$/, "");
  if (!location.pathname.startsWith(base + "/")) return;
  const page = location.pathname.slice(base.length).match(/^\/([^/]+)\/([^/]+)\/pulls(?:\/(\d+))?/);
  if (!page) return;
  const [, owner, repo, number] = page;
  const LABELS = { building: "Preparing", testing: "Testing", passed: "Passed", failed: "Failed", queued: "Waiting" };
  const COLORS = { passed: "var(--color-green)", failed: "var(--color-red)", queued: "var(--color-text-light-2)" };
  let panel, last;

  const el = (tag, text, className) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (className) node.className = className;
    return node;
  };

  const mount = () => {
    if (panel) return;
    panel = el("div", "", "ui segment");
    panel.setAttribute("role", "status");
    const merge = document.querySelector(".timeline-item.comment.merge.box > .content") ||
      document.querySelector(".issue-content-left .ui.timeline");
    const list = document.querySelector(".list-header");
    if (number && merge) merge.append(panel);
    else if (!number && list) list.before(panel);
    else panel = undefined;
  };

  const row = (item) => {
    const line = el("div");
    const dot = el("span", "● ");
    dot.style.color = COLORS[item.status] || "var(--color-primary)";
    dot.setAttribute("aria-hidden", "true");
    const link = el("a", `#${item.pull_request}${item.title ? " · " + item.title : ""}`);
    link.href = `${base}/${owner}/${repo}/pulls/${item.pull_request}`;
    const car = item.position ? ` · Car ${item.position}` : "";
    line.append(dot, link, `${car} · ${LABELS[item.status] || item.status}`);
    if (String(item.pull_request) === number) line.style.fontWeight = "600";
    return line;
  };

  const render = (data) => {
    panel.replaceChildren(el("strong", "QuQu merge train"));
    for (const train of data.trains) {
      if (data.trains.length > 1) panel.append(el("div", train.branch));
      if (train.halted) panel.append(el("div", `Halted: ${train.halted}`));
      else if (train.failing) panel.append(el("div", "The last pass failed; this may be out of date."));
      if (!train.items.length) panel.append(el("div", "The merge train is empty."));
      panel.append(...train.items.map(row));
    }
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
      if (panel && last !== null) panel.replaceChildren("Merge train status unavailable.");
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
