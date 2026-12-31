/* Single source of truth for Global Navigation & Footer across EVERY page, featuring the official Memnos layered purple mark. */
(function () {
  const path = window.location.pathname.split("/").pop() || "index.html";
  const pageKey = path === "" ? "index.html" : path;

  const brandMark = `<img src="media/memnos-logo.svg" alt="" class="site-brand-icon" width="26" height="26" aria-hidden="true" />`;

  const navItems = [
    { href: "why-memnos.html", label: "Why Memnos", match: "why-memnos.html" },
    { href: "index.html#coordination", label: "Coordination", match: "__coord__" },
    { href: "desktop.html", label: "Desktop", match: "desktop.html" },
    { href: "platform.html", label: "For Platforms", match: "platform.html" },
    { href: "blog.html", label: "Blog", match: "blog" },
    { href: "pricing.html", label: "Pricing", match: "pricing.html" },
  ];

  const navLinksHtml = navItems
    .map((item) => {
      const isMatch =
        item.match === "blog"
          ? pageKey.startsWith("blog")
          : pageKey === item.match;
      const current = isMatch ? ' aria-current="page"' : "";
      return `<a href="${item.href}"${current}>${item.label}</a>`;
    })
    .join("");

  const headerHtml = `
    <header class="site-header" role="banner">
      <div class="site-header-inner">
        <a href="index.html" class="site-brand" aria-label="Memnos Home">
          ${brandMark}
          <span>memnos</span>
        </a>
        <nav class="site-nav" aria-label="Primary">
          ${navLinksHtml}
        </nav>
        <div class="site-actions">
          <a href="https://relay.memnos.net/download/macos?src=nav" class="site-dl-pill" data-memnos-dl="auto" data-memnos-src="nav" title="Download MEMNOS Desktop App">
            <img src="media/memnos-logo.svg" alt="" width="20" height="20" aria-hidden="true" />
            <span>Download App</span>
            <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M8 2.5v8M4.5 7.5 8 11l3.5-3.5M2.5 13.5h11"/>
            </svg>
          </a>
          <a href="pricing.html#cloud-access" class="site-nav-cta">Request early access</a>
        </div>
        <button class="mobile-menu-btn" type="button" aria-label="Toggle menu" aria-expanded="false" id="mobileMenuToggle">
          <svg width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round">
            <line x1="3" y1="6" x2="17" y2="6"/>
            <line x1="3" y1="14" x2="17" y2="14"/>
          </svg>
        </button>
      </div>
    </header>
    <div class="mobile-drawer" id="mobileDrawer" aria-hidden="true">
      <a href="index.html">Home</a>
      ${navLinksHtml}
      <a href="https://relay.memnos.net/download/macos?src=nav" data-memnos-dl="auto" data-memnos-src="nav">Download MEMNOS App</a>
      <a href="pricing.html#cloud-access" style="color: var(--accent);">Request early access</a>
    </div>
  `;

  const footerHtml = `
    <footer class="site-footer" role="contentinfo">
      <div class="site-footer-grid">
        <div class="footer-col">
          <a href="index.html" class="site-brand" style="margin-bottom: 10px;">
            ${brandMark}
            <span>memnos</span>
          </a>
          <p class="t-caption" style="max-width: 28ch;">
            Shared memory and live coordination for AI agents, across tools and machines.
          </p>
        </div>
        <div class="footer-col">
          <h4>Product</h4>
          <ul>
            <li><a href="index.html#memory">Memory</a></li>
            <li><a href="index.html#coordination">Coordination</a></li>
            <li><a href="desktop.html">Memnos Desktop</a></li>
            <li><a href="pricing.html">Pricing</a></li>
          </ul>
        </div>
        <div class="footer-col">
          <h4>Why Memnos</h4>
          <ul>
            <li><a href="why-memnos.html">Architecture review</a></li>
            <li><a href="index.html#benchmarks">Benchmarks</a></li>
            <li><a href="blog.html">Engineering blog</a></li>
            <li><a href="platform.html">For Platforms</a></li>
            <li><a href="index.html#explainer">Interactive demo</a></li>
            <li><a href="pricing.html#self-hosted">Open-source edition</a></li>
          </ul>
        </div>
        <div class="footer-col">
          <h4>Solutions</h4>
          <ul>
            <li><a href="index.html#security">Access &amp; namespaces</a></li>
            <li><a href="platform.html">Production AI apps</a></li>
            <li><a href="desktop.html">Team visibility</a></li>
            <li><a href="pricing.html#cloud-access">Cloud early access</a></li>
          </ul>
        </div>
        <div class="footer-col">
          <h4>Docs &amp; Open Source</h4>
          <ul>
            <li><a href="https://github.com/thameema/memnos#readme">GitHub README &amp; Docs</a></li>
            <li><a href="https://github.com/thameema/memnos">Source code</a></li>
            <li><a href="https://pypi.org/project/memnos/">Python package</a></li>
            <li><a href="mailto:hello@memnos.net">Contact</a></li>
          </ul>
        </div>
      </div>
      <div class="site-footer-bottom">
        <span>Memnos. Shared memory and coordination for AI agents.</span>
        <span>Memnos Cloud (Early Access) and Apache-2.0 Open Source</span>
      </div>
    </footer>
  `;

  const headerMount = document.getElementById("site-header-mount");
  if (headerMount) headerMount.outerHTML = headerHtml;

  const footerMount = document.getElementById("site-footer-mount");
  if (footerMount) footerMount.outerHTML = footerHtml;

  const toggle = document.getElementById("mobileMenuToggle");
  const drawer = document.getElementById("mobileDrawer");
  if (toggle && drawer) {
    toggle.addEventListener("click", () => {
      const open = drawer.classList.toggle("open");
      toggle.setAttribute("aria-expanded", String(open));
      drawer.setAttribute("aria-hidden", String(!open));
    });
    drawer.querySelectorAll("a").forEach((a) => {
      a.addEventListener("click", () => {
        drawer.classList.remove("open");
        toggle.setAttribute("aria-expanded", "false");
        drawer.setAttribute("aria-hidden", "true");
      });
    });
  }

  // Auto-detect OS, route downloads through the zero-404 tracked redirector, and fire GA4 events.
  const FALLBACK_VER = "0.3.3";
  const DL_RELAY = "https://relay.memnos.net/download";
  const ua = (navigator.userAgentData?.platform || navigator.platform || navigator.userAgent || "").toLowerCase();
  const detectedOs = ua.includes("win") ? "windows" : (ua.includes("linux") && !ua.includes("android")) ? "linux" : "macos";
  let liveVersion = FALLBACK_VER;

  const labels = {
    macos: "macOS (.dmg)",
    linux: "Linux (.deb)",
    windows: "Windows (.zip)",
  };
  const exts = { macos: "dmg", linux: "deb", windows: "zip" };

  function applyDownloadLinks(ver) {
    const cleanVer = String(ver || FALLBACK_VER).replace(/^v/, "");
    liveVersion = cleanVer;
    document.querySelectorAll("[data-memnos-ver]").forEach((el) => {
      el.textContent = `v${cleanVer}`;
    });
    document.querySelectorAll("[data-memnos-dl]").forEach((el) => {
      const target = el.getAttribute("data-memnos-dl");
      const os = target === "auto" ? detectedOs : target;
      const src = el.getAttribute("data-memnos-src") || (pageKey === "desktop.html" ? "desktop" : "web");
      if (labels[os]) {
        el.setAttribute("href", `${DL_RELAY}/${os}?src=${encodeURIComponent(src)}`);
        el.setAttribute("data-resolved-os", os);
      }
      const prefix = el.getAttribute("data-memnos-dl-label");
      const textEl = el.querySelector("[data-memnos-dl-text]");
      if (target === "auto" && textEl && prefix && labels[os]) {
        textEl.textContent = prefix === "Download for" ? `Download for ${labels[os]}` : `${prefix} (${labels[os]})`;
      }
    });
  }

  applyDownloadLinks(FALLBACK_VER);

  // Track download clicks in Google Analytics (GA4) in addition to server-side country/OS telemetry.
  document.querySelectorAll("[data-memnos-dl]").forEach((el) => {
    el.addEventListener("click", () => {
      const os = el.getAttribute("data-resolved-os") || detectedOs;
      const src = el.getAttribute("data-memnos-src") || (pageKey === "desktop.html" ? "desktop" : "web");
      if (typeof window.gtag === "function") {
        window.gtag("event", "file_download", {
          file_name: `memnos-${liveVersion}-${os}.${exts[os] || "bin"}`,
          file_extension: exts[os] || "bin",
          link_url: el.getAttribute("href") || "",
          platform: os,
          version: `v${liveVersion}`,
          source: src,
        });
        window.gtag("event", "memnos_app_download", {
          platform: os,
          version: `v${liveVersion}`,
          source: src,
        });
      }
    });
  });

  // Update displayed version badge from the newest release that actually has desktop installers uploaded.
  fetch("https://api.github.com/repos/thameema/memnos/releases?per_page=5", { headers: { Accept: "application/vnd.github+json" } })
    .then((r) => (r.ok ? r.json() : null))
    .then((rels) => {
      if (!Array.isArray(rels)) return;
      const re = detectedOs === "windows" ? /windows.*\.zip$/i : detectedOs === "linux" ? /\.deb$/i : /\.dmg$/i;
      const ready = rels.find((r) => !r.draft && !r.prerelease && Array.isArray(r.assets) && r.assets.some((a) => re.test(a.name || "")));
      if (ready?.tag_name) applyDownloadLinks(ready.tag_name);
    })
    .catch(() => {});

  document.querySelectorAll("[data-copy-brew]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const cmd = btn.getAttribute("data-copy-brew") || "";
      if (!cmd || !navigator.clipboard) return;
      const orig = btn.textContent;
      navigator.clipboard.writeText(cmd).then(() => {
        btn.textContent = "Copied!";
        if (typeof window.gtag === "function") {
          window.gtag("event", "memnos_brew_copy", { version: `v${liveVersion}` });
        }
        setTimeout(() => { btn.textContent = orig; }, 1600);
      }).catch(() => {});
    });
  });
})();
