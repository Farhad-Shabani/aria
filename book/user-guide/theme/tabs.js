// Platform tabs. Wrap a page's per-platform sections, each an H3 whose id ends
// in `mac` or `linux` (`{#mac}`, `{#setup-linux}`), in
// `<div class="platform-tabs">` with blank lines inside. A `<p class="requires">`
// in a section shows at the right of the tab row. Without this script the
// sections show one after another.
(() => {
  const LABELS = { mac: "macOS", linux: "Linux" };
  const KEY = "aria-platform";
  // Reading or writing site data throws when the browser blocks it.
  const remembered = () => { try { return localStorage.getItem(KEY); } catch { return null; } };
  const remember = (platform) => { try { localStorage.setItem(KEY, platform); } catch {} };
  const groups = [...document.querySelectorAll(".platform-tabs")];
  const platformOf = (id) => id.match(/(mac|linux)$/)[0];
  if (!groups.length) return;

  const sets = groups.map((group) => {
    const heads = [...group.children].filter((el) => el.tagName === "H3" && el.id);
    const panels = heads.map((head) => {
      const nodes = [];
      for (let n = head; n && (n === head || n.tagName !== "H3"); n = n.nextElementSibling) nodes.push(n);
      const panel = document.createElement("section");
      panel.className = "tab-panel";
      panel.id = `${head.id}-panel`;
      panel.dataset.platform = platformOf(head.id);
      panel.setAttribute("role", "tabpanel");
      panel.setAttribute("aria-labelledby", `${head.id}-tab`);
      head.before(panel);
      panel.append(...nodes);
      return panel;
    });
    const list = document.createElement("div");
    list.className = "tab-list";
    list.setAttribute("role", "tablist");
    const tabs = heads.map((head) => {
      const tab = document.createElement("button");
      tab.type = "button";
      tab.id = `${head.id}-tab`;
      tab.dataset.platform = platformOf(head.id);
      tab.dataset.target = head.id;
      tab.textContent = LABELS[platformOf(head.id)];
      tab.setAttribute("role", "tab");
      tab.setAttribute("aria-controls", `${head.id}-panel`);
      return tab;
    });
    const meta = document.createElement("span");
    meta.className = "tab-meta";
    meta.setAttribute("aria-hidden", "true");
    list.append(...tabs, meta);
    group.prepend(list);
    group.classList.add("ready");
    return { group, tabs, panels, meta };
  });

  function select(platform) {
    for (const { tabs, panels, meta } of sets) {
      tabs.forEach((tab, i) => {
        const on = tab.dataset.platform === platform;
        tab.setAttribute("aria-selected", on);
        tab.tabIndex = on ? 0 : -1;
        panels[i].hidden = !on;
        if (on) meta.textContent = panels[i].querySelector(".requires")?.textContent || "";
      });
    }
  }

  function followHash() {
    let id;
    try { id = decodeURIComponent(location.hash.slice(1)); } catch { return; }
    const target = id && document.getElementById(id);
    const panel = target && target.closest(".tab-panel");
    if (!panel) return;
    select(panel.dataset.platform);
    (target === panel.firstElementChild ? panel.parentElement : target).scrollIntoView();
  }

  for (const { tabs } of sets) {
    tabs.forEach((tab, i) => {
      tab.addEventListener("click", () => {
        remember(tab.dataset.platform);
        history.replaceState(null, "", `#${tab.dataset.target}`);
        select(tab.dataset.platform);
      });
      tab.addEventListener("keydown", (event) => {
        const to = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: tabs.length - 1 }[event.key];
        if (to === undefined) return;
        event.preventDefault();
        const next = tabs[(to + tabs.length) % tabs.length];
        next.focus();
        next.click();
      });
    });
  }

  const platform = navigator.userAgentData?.platform || navigator.platform || "";
  window.addEventListener("hashchange", followHash);
  select(remembered() || (/linux/i.test(platform) && !/android/i.test(navigator.userAgent) ? "linux" : "mac"));
  followHash();
})();
