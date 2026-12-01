const search = document.querySelector("#search");
const results = document.querySelector("#search-results");
const status = document.querySelector("#search-status");
const home = new URL(document.querySelector(".brand").href);
const mobile = window.matchMedia("(max-width: 47rem)");
const navigation = document.querySelector("#navigation");
const themeToggle = document.querySelector("#theme-toggle");
const darkScheme = window.matchMedia("(prefers-color-scheme: dark)");

function updateNavigation() {
  if (navigation) navigation.open = !mobile.matches;
}

function effectiveTheme() {
  const explicit = document.documentElement.dataset.theme;
  if (explicit === "dark" || explicit === "light") return explicit;
  return darkScheme.matches ? "dark" : "light";
}

function syncThemeButton() {
  if (!themeToggle) return;
  const dark = effectiveTheme() === "dark";
  themeToggle.textContent = dark ? "Light" : "Dark";
  themeToggle.setAttribute("aria-pressed", String(dark));
  themeToggle.setAttribute("aria-label", dark ? "Switch to light theme" : "Switch to dark theme");
}

if (themeToggle) {
  themeToggle.hidden = false;
  syncThemeButton();
  themeToggle.addEventListener("click", () => {
    const next = effectiveTheme() === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    try {
      localStorage.setItem("cps-theme", next);
    } catch (e) {}
    syncThemeButton();
  });
  darkScheme.addEventListener("change", syncThemeButton);
}

// Add copy buttons to fenced and synopsis code blocks.
for (const pre of document.querySelectorAll("article pre")) {
  const wrapper = document.createElement("div");
  wrapper.className = "code-block";
  pre.parentNode.insertBefore(wrapper, pre);
  wrapper.append(pre);

  const button = document.createElement("button");
  button.type = "button";
  button.className = "copy-code";
  button.textContent = "Copy";
  button.setAttribute("aria-label", "Copy code to clipboard");
  let resetTimer = null;
  button.addEventListener("click", async () => {
    const text = pre.textContent || "";
    try {
      await navigator.clipboard.writeText(text);
    } catch (e) {
      const area = document.createElement("textarea");
      area.value = text;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.append(area);
      area.select();
      document.execCommand("copy");
      area.remove();
    }
    button.textContent = "Copied";
    button.dataset.copied = "true";
    clearTimeout(resetTimer);
    resetTimer = setTimeout(() => {
      button.textContent = "Copy";
      delete button.dataset.copied;
    }, 1800);
  });
  wrapper.append(button);
}

updateNavigation();
mobile.addEventListener("change", updateNavigation);

let activeIndex = -1;
let statusTimer = null;

function setExpanded(open) {
  if (search) search.setAttribute("aria-expanded", String(open));
}

function closeSearch() {
  if (!results) return;
  results.hidden = true;
  setExpanded(false);
  activeIndex = -1;
  clearTimeout(statusTimer);
  if (status) status.textContent = "";
}

function highlightText(container, text, words) {
  if (!text) return;
  const escaped = words.map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const pattern = new RegExp(`(${escaped.join("|")})`, "gi");
  let last = 0;
  let match;
  while ((match = pattern.exec(text)) !== null) {
    if (match.index > last) container.append(text.slice(last, match.index));
    const mark = document.createElement("mark");
    mark.textContent = match[0];
    container.append(mark);
    last = match.index + match[0].length;
  }
  if (last < text.length) container.append(text.slice(last));
}

function buildSnippet(body, lowerBody, words) {
  if (!body) return "";
  let first = -1;
  for (const word of words) {
    const pos = lowerBody.indexOf(word);
    if (pos !== -1 && (first === -1 || pos < first)) first = pos;
  }
  if (first === -1) return "";
  const start = Math.max(0, first - 45);
  const end = Math.min(body.length, start + 150);
  const prefix = start > 0 ? "…" : "";
  const suffix = end < body.length ? "…" : "";
  return `${prefix}${body.slice(start, end).trim()}${suffix}`;
}

function moveSelection(delta) {
  const links = results.querySelectorAll("a");
  if (!links.length) return;
  if (activeIndex >= 0 && links[activeIndex]) {
    links[activeIndex].removeAttribute("aria-selected");
  }
  activeIndex = (activeIndex + delta + links.length) % links.length;
  const current = links[activeIndex];
  current.setAttribute("aria-selected", "true");
  current.scrollIntoView({ block: "nearest" });
}

if (window.cpsSearch && search && results) {
  const index = window.cpsSearch.map(([title, heading, path, body]) => {
    const titleLower = title.toLowerCase();
    const headingLower = heading.toLowerCase();
    const bodyLower = body.toLowerCase();
    const labelsLower = `${titleLower} ${headingLower}`;
    const isMan = path.startsWith("reference/man/");
    return { title, heading, path, body, titleLower, headingLower, labelsLower, bodyLower, isMan };
  });

  function updateSearch() {
    const raw = search.value.toLowerCase().trim();
    const words = raw.split(/\s+/).filter(Boolean);
    if (!words.length) {
      closeSearch();
      return;
    }

    const matches = [];
    for (const entry of index) {
      const allMatch = words.every((w) => entry.labelsLower.includes(w) || entry.bodyLower.includes(w));
      if (!allMatch) continue;
      let score = 0;
      if (entry.titleLower === raw || entry.headingLower === raw) score += 20;
      if (entry.labelsLower.includes(raw)) score += 8;
      for (const w of words) {
        if (entry.titleLower.includes(w)) score += 4;
        if (entry.headingLower.includes(w)) score += 3;
      }
      // Slightly prefer narrative guides over raw man page entries on ties.
      if (!entry.isMan) score += 1;
      matches.push({ entry, score });
    }

    matches.sort((a, b) => b.score - a.score);
    results.replaceChildren();
    activeIndex = -1;
    const shown = matches.slice(0, 10);

    if (shown.length) {
      const meta = document.createElement("p");
      meta.className = "results-meta";
      meta.textContent =
        matches.length > shown.length
          ? `Showing ${shown.length} of ${matches.length} matching sections`
          : `${matches.length} matching ${matches.length === 1 ? "section" : "sections"}`;
      results.append(meta);

      const list = document.createElement("ul");
      for (const { entry } of shown) {
        const item = document.createElement("li");
        const link = document.createElement("a");
        link.href = new URL(entry.path, home);

        const titleEl = document.createElement("span");
        titleEl.className = "result-title";
        highlightText(titleEl, entry.heading || entry.title, words);
        link.append(titleEl);

        if (entry.heading) {
          const context = document.createElement("span");
          context.className = "result-context";
          context.textContent = entry.title;
          link.append(context);
        }

        const snippet = buildSnippet(entry.body, entry.bodyLower, words);
        if (snippet) {
          const snippetEl = document.createElement("span");
          snippetEl.className = "result-snippet";
          highlightText(snippetEl, snippet, words);
          link.append(snippetEl);
        }

        item.append(link);
        list.append(item);
      }
      results.append(list);
      clearTimeout(statusTimer);
      statusTimer = setTimeout(() => {
        status.textContent = meta.textContent;
      }, 250);
    } else {
      const message = document.createElement("p");
      message.className = "results-empty";
      message.textContent = "No matching sections.";
      results.append(message);
      clearTimeout(statusTimer);
      statusTimer = setTimeout(() => {
        status.textContent = message.textContent;
      }, 250);
    }

    results.hidden = false;
    setExpanded(true);
  }

  search.closest(".search").hidden = false;
  search.addEventListener("input", updateSearch);
  search.addEventListener("focus", updateSearch);
  search.addEventListener("keydown", (event) => {
    if (results.hidden) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      moveSelection(1);
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      moveSelection(-1);
    } else if (event.key === "Enter") {
      const links = results.querySelectorAll("a");
      const target = activeIndex >= 0 ? links[activeIndex] : links[0];
      if (target) {
        event.preventDefault();
        target.click();
      }
    }
  });
  results.addEventListener("click", closeSearch);
  document.addEventListener("click", (event) => {
    if (!event.target.closest(".search")) closeSearch();
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !results.hidden) {
      search.focus();
      closeSearch();
    } else if (
      event.key === "/" &&
      !event.ctrlKey &&
      !event.metaKey &&
      !event.altKey &&
      !/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName || "") &&
      !document.activeElement?.isContentEditable
    ) {
      event.preventDefault();
      search.focus();
      search.select();
    }
  });
}
