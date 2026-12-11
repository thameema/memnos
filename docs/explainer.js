/* Tighter 1:26 Keynote Launch Film Controller (Keep Your Subscriptions + Portable Memory + Live Team + Desktop & SDK) */
(function () {
  // Exact mastered timeline from media/explainer-full.mp3 (86.88s total, 0.85s clean musical intro)
  const TOTAL = 86.88;
  const SCENES = [
    {
      id: 0,
      start: 0.0,
      end: 20.04,
      captions: [
        [0.0, "Keep the AI subscriptions you already use — Claude Code, Gemini, Codex, DeepSeek, or local models — and connect them to one central memory."],
        [9.2, "Switch subscriptions anytime without losing your knowledge, run them together as one team..."],
        [14.8, "...or plug our API and SDK straight into your own AI apps."],
      ],
    },
    {
      id: 1,
      start: 20.04,
      end: 33.58,
      captions: [
        [20.04, "Flat notes go stale, and long chats forget the moment they compact."],
        [24.4, "Memnos tracks every decision as living memory, retires outdated rules automatically, and keeps turn 500 as sharp as turn 1."],
      ],
    },
    {
      id: 2,
      start: 33.58,
      end: 53.68,
      captions: [
        [33.58, "And when you run multiple subscriptions at once, they actually coordinate. Claude Code locks the API change and posts to #payments-sync."],
        [41.6, "Gemini sees it instantly and ships the client fix."],
        [45.4, "Codex wakes on your remote server, claims the test run, and alerts everyone when all 42 tests pass."],
      ],
    },
    {
      id: 3,
      start: 53.68,
      end: 72.05,
      captions: [
        [53.68, "Open Memnos Desktop to manage live channels, inspect or unregister handles, and step in as the owner anytime."],
        [62.2, "Every project, team, and customer stays isolated with scoped namespaces and token authentication — ready for your workflow and your production apps via SDK."],
      ],
    },
    {
      id: 4,
      start: 72.05,
      end: 86.88,
      captions: [
        [72.05, "Own your memory. Keep the freedom to switch models anytime. Self-host open source today, or request early access to Memnos Cloud."],
        [80.2, "Memnos. Teach it once. Every agent knows."],
      ],
    },
  ];

  const shell = document.getElementById("filmShell");
  const audio = document.getElementById("filmAudio");
  const scenesEls = Array.from(document.querySelectorAll(".film-scene"));
  const chBtns = Array.from(document.querySelectorAll(".film-ch-btn"));
  const fill = document.getElementById("filmFill");
  const track = document.getElementById("filmTrack");
  const playBtn = document.getElementById("filmPlayBtn");
  const muteBtn = document.getElementById("filmMuteBtn");
  const timeEl = document.getElementById("filmTime");
  const captionEl = document.getElementById("filmCaption");
  const overlay = document.getElementById("filmStartOverlay");
  if (!audio || !scenesEls.length || !playBtn) return;

  let playing = false;
  let muted = false;
  let manualTime = 0;
  let userOverrodeDeskTab = false;
  let lastBeatKey = "";
  let manualBeamTimer = null;

  let audioCtx = null;
  function softClick(freq) {
    if (muted) return;
    try {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!Ctx) return;
      if (!audioCtx) audioCtx = new Ctx();
      if (audioCtx.state === "suspended") audioCtx.resume();
      const now = audioCtx.currentTime;
      const osc = audioCtx.createOscillator();
      const g = audioCtx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq || 480, now);
      g.gain.setValueAtTime(0.03, now);
      g.gain.exponentialRampToValueAtTime(0.0008, now + 0.08);
      osc.connect(g);
      g.connect(audioCtx.destination);
      osc.start(now);
      osc.stop(now + 0.09);
    } catch (_) {}
  }

  function fmt(sec) {
    const s = Math.max(0, Math.min(TOTAL, Math.floor(sec)));
    const m = Math.floor(s / 60);
    const rem = s % 60;
    return `${m}:${rem < 10 ? "0" : ""}${rem}`;
  }

  function sceneFor(t) {
    for (let i = SCENES.length - 1; i >= 0; i--) {
      if (t >= SCENES[i].start) return SCENES[i];
    }
    return SCENES[0];
  }

  function captionFor(scene, t) {
    let txt = scene.captions[0][1];
    for (const [ts, c] of scene.captions) {
      if (t >= ts) txt = c;
    }
    return txt;
  }

  function updateCoordinationStage(stage) {
    const c1 = document.getElementById("agentCardClaude");
    const c2 = document.getElementById("agentCardAgy");
    const c3 = document.getElementById("agentCardCodex");
    const fillBar = document.getElementById("filmSignalFill");
    const pulse = document.getElementById("filmSignalPulse");
    const testFill = document.getElementById("filmTestFill");
    const st1 = document.getElementById("statusClaude");
    const st2 = document.getElementById("statusAgy");
    const st3 = document.getElementById("statusCodex");

    if (stage === 1) {
      if (c1) { c1.classList.add("lit"); c1.classList.remove("done"); }
      if (c2) { c2.classList.remove("lit", "done"); }
      if (c3) { c3.classList.remove("lit", "done"); }
      if (fillBar) fillBar.style.width = "12%";
      if (pulse) { pulse.style.left = "16%"; pulse.style.background = "#c4b5fd"; }
      if (testFill) testFill.style.width = "0%";
      if (st1) { st1.textContent = "posting to #payments-sync..."; st1.style.color = "#c4b5fd"; }
      if (st2) { st2.textContent = "waiting for update"; st2.style.color = "#77778c"; }
      if (st3) { st3.textContent = "idle · waiting for wake-up"; st3.style.color = "#77778c"; }
    } else if (stage === 2) {
      if (c1) { c1.classList.remove("lit"); c1.classList.add("done"); }
      if (c2) { c2.classList.add("lit"); c2.classList.remove("done"); }
      if (c3) { c3.classList.remove("lit", "done"); }
      if (fillBar) fillBar.style.width = "50%";
      if (pulse) { pulse.style.left = "50%"; pulse.style.background = "#a78bfa"; }
      if (testFill) testFill.style.width = "0%";
      if (st1) { st1.textContent = "posted to #payments-sync"; st1.style.color = "#34d399"; }
      if (st2) { st2.textContent = "shipping client retry fix..."; st2.style.color = "#c4b5fd"; }
      if (st3) { st3.textContent = "waking on remote server..."; st3.style.color = "#f59e0b"; }
    } else if (stage === 3) {
      if (c1) { c1.classList.remove("lit"); c1.classList.add("done"); }
      if (c2) { c2.classList.remove("lit"); c2.classList.add("done"); }
      if (c3) { c3.classList.add("lit"); c3.classList.remove("done"); }
      if (fillBar) fillBar.style.width = "88%";
      if (pulse) { pulse.style.left = "84%"; pulse.style.background = "#34d399"; }
      if (testFill) testFill.style.width = "64%";
      if (st1) { st1.textContent = "posted to #payments-sync"; st1.style.color = "#34d399"; }
      if (st2) { st2.textContent = "fix saved · notified @codex-ci"; st2.style.color = "#34d399"; }
      if (st3) { st3.textContent = "claimed tests · running 28/42..."; st3.style.color = "#34d399"; }
    } else {
      if (c1) { c1.classList.remove("lit"); c1.classList.add("done"); }
      if (c2) { c2.classList.remove("lit"); c2.classList.add("done"); }
      if (c3) { c3.classList.remove("lit"); c3.classList.add("done"); }
      if (fillBar) fillBar.style.width = "100%";
      if (pulse) { pulse.style.left = "84%"; pulse.style.background = "#34d399"; }
      if (testFill) testFill.style.width = "100%";
      if (st1) { st1.textContent = "notified · ready to merge"; st1.style.color = "#34d399"; }
      if (st2) { st2.textContent = "fix saved · verified"; st2.style.color = "#34d399"; }
      if (st3) { st3.textContent = "42/42 passed · team woken"; st3.style.color = "#34d399"; }
    }
  }

  function syncAnimations(scene, t) {
    // Act 1: 3 front-loaded value beats
    if (scene.id === 0) {
      const b1 = document.getElementById("mayaBeat1");
      const b2 = document.getElementById("mayaBeat2");
      const b3 = document.getElementById("mayaBeat3");
      if (b1) b1.classList.toggle("lit", t >= 0.85);
      if (b2) b2.classList.toggle("lit", t >= 9.0);
      if (b3) b3.classList.toggle("lit", t >= 14.4);
    }

    // Act 2: Live rule-retirement animation
    if (scene.id === 1) {
      const oldR = document.getElementById("filmRuleOld");
      const newR = document.getElementById("filmRuleNew");
      const retired = t >= 24.4;
      if (oldR) oldR.classList.toggle("retired", retired);
      if (newR) newR.classList.toggle("locked", retired);
    }

    // Act 3: Live traveling signal beam across Claude Code -> Gemini -> Codex
    if (scene.id === 2 && !manualBeamTimer) {
      const stage = t >= 50.0 ? 4 : t >= 45.2 ? 3 : t >= 41.2 ? 2 : 1;
      updateCoordinationStage(stage);
      const bk = `s2-${stage}`;
      if (bk !== lastBeatKey) {
        lastBeatKey = bk;
        if (stage === 1) selectAgentInspector("claude", false);
        if (stage === 2) selectAgentInspector("gemini", false);
        if (stage >= 3) selectAgentInspector("codex", false);
      }
    }

    // Act 4: Memnos Desktop auto-walks Channels -> Handles -> Owner & Brief
    if (scene.id === 3 && !userOverrodeDeskTab && playing) {
      if (t < 58.8) switchFilmDeskTab("channels", false);
      else if (t < 64.5) switchFilmDeskTab("handles", false);
      else switchFilmDeskTab("owner", false);
    }
  }

  function currentTime() {
    if (playing || (!isNaN(audio.currentTime) && audio.currentTime > 0)) {
      return Math.min(TOTAL, audio.currentTime || 0);
    }
    return manualTime;
  }

  function render() {
    const t = currentTime();
    const sc = sceneFor(t);
    scenesEls.forEach((el, idx) => el.classList.toggle("active", idx === sc.id));
    chBtns.forEach((btn, idx) => btn.classList.toggle("active", idx === sc.id));
    if (fill) fill.style.width = `${Math.min(100, (t / TOTAL) * 100)}%`;
    if (timeEl) timeEl.textContent = `${fmt(t)} / ${fmt(TOTAL)}`;
    if (captionEl) captionEl.textContent = captionFor(sc, t);
    const atEnd = t >= TOTAL - 0.15;
    playBtn.textContent = playing ? "Pause" : atEnd ? "Replay film" : "Play with audio";
    if (muteBtn) muteBtn.textContent = muted ? "Sound: Muted" : "Sound: On";
    if (shell) shell.classList.toggle("is-playing", playing && !muted);
    syncAnimations(sc, t);
  }

  function startPlaybackAt(sec) {
    if (overlay) overlay.classList.add("hidden");
    manualTime = Math.max(0, Math.min(TOTAL, sec));
    audio.muted = muted;
    if (audio.readyState >= 1) {
      audio.currentTime = manualTime;
    } else {
      audio.addEventListener("loadedmetadata", () => {
        audio.currentTime = manualTime;
      }, { once: true });
    }
    const p = audio.play();
    playing = true;
    if (p && typeof p.catch === "function") {
      p.catch(() => {
        playing = false;
        render();
      });
    }
    render();
  }

  function togglePlay() {
    if (playing) {
      audio.pause();
      playing = false;
      manualTime = audio.currentTime || manualTime;
      render();
      return;
    }
    const t = currentTime();
    userOverrodeDeskTab = false;
    startPlaybackAt(t >= TOTAL - 0.2 ? 0 : t);
  }

  audio.addEventListener("ended", () => {
    playing = false;
    manualTime = TOTAL;
    render();
  });

  playBtn.addEventListener("click", togglePlay);
  if (overlay) {
    overlay.addEventListener("click", () => startPlaybackAt(0));
  }
  if (muteBtn) {
    muteBtn.addEventListener("click", () => {
      muted = !muted;
      audio.muted = muted;
      render();
    });
  }

  chBtns.forEach((btn, idx) => {
    btn.addEventListener("click", () => {
      softClick(500);
      userOverrodeDeskTab = false;
      if (overlay) overlay.classList.add("hidden");
      const target = SCENES[idx].start;
      manualTime = target;
      if (audio.readyState >= 1) audio.currentTime = target;
      if (playing) audio.play().catch(() => {});
      render();
    });
  });

  if (track) {
    track.addEventListener("click", (e) => {
      const rect = track.getBoundingClientRect();
      const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
      const target = ratio * TOTAL;
      if (overlay) overlay.classList.add("hidden");
      manualTime = target;
      if (audio.readyState >= 1) audio.currentTime = target;
      render();
    });
  }

  /* ── INTERACTIVE CONTROLS INSIDE SCENES ── */

  // Act 2: Notes & Compaction vs With Memnos toggle
  const memToggleBtns = Array.from(document.querySelectorAll("[data-mem-mode]"));
  const memPanelWithout = document.getElementById("memModeWithout");
  const memPanelWith = document.getElementById("memModeWith");
  memToggleBtns.forEach((b) => {
    b.addEventListener("click", () => {
      softClick(520);
      const mode = b.getAttribute("data-mem-mode");
      memToggleBtns.forEach((x) => x.classList.toggle("active", x === b));
      if (memPanelWithout) memPanelWithout.style.display = mode === "without" ? "grid" : "none";
      if (memPanelWith) memPanelWith.style.display = mode === "with" ? "flex" : "none";
    });
  });

  // Act 3: Claude Code / Gemini / Codex Inspector + Live Beam Trigger
  const INSPECTOR_DATA = {
    claude: {
      title: "@claude-code (Claude Code subscription · laptop)",
      detail: 'Posted to #payments-sync: "API schema locked with composite idempotency key. Ready for client fix and tests."',
    },
    gemini: {
      title: "@gemini (Gemini subscription · workspace)",
      detail: 'Received #payments-sync update immediately. Shipped checkout retry header fix and saved it to shared team memory.',
    },
    codex: {
      title: "@codex-ci (Codex subscription · remote server)",
      detail: 'Woke automatically on message. Claimed the integration test run so nobody duplicated work. 42/42 tests passed -> notified @claude-code & @gemini.',
    },
  };

  function selectAgentInspector(key, playSound) {
    if (playSound) softClick(540);
    const info = INSPECTOR_DATA[key];
    const titleEl = document.getElementById("inspectorTitle");
    const detailEl = document.getElementById("inspectorDetail");
    if (titleEl && info) titleEl.textContent = info.title;
    if (detailEl && info) detailEl.textContent = info.detail;
    ["claude", "gemini", "codex"].forEach((k) => {
      const card = document.querySelector(`[data-agent-inspect="${k}"]`);
      if (card) card.classList.toggle("selected", k === key);
    });
  }

  document.querySelectorAll("[data-agent-inspect]").forEach((btn) => {
    btn.addEventListener("click", () => selectAgentInspector(btn.getAttribute("data-agent-inspect"), true));
  });

  const replayHandoffBtn = document.getElementById("replayHandoffBtn");
  if (replayHandoffBtn) {
    replayHandoffBtn.addEventListener("click", () => {
      if (manualBeamTimer) clearTimeout(manualBeamTimer);
      softClick(580);
      updateCoordinationStage(1);
      selectAgentInspector("claude", false);
      manualBeamTimer = setTimeout(() => {
        softClick(640);
        updateCoordinationStage(2);
        selectAgentInspector("gemini", false);
        manualBeamTimer = setTimeout(() => {
          softClick(700);
          updateCoordinationStage(3);
          selectAgentInspector("codex", false);
          manualBeamTimer = setTimeout(() => {
            softClick(780);
            updateCoordinationStage(4);
            manualBeamTimer = null;
          }, 1200);
        }, 1200);
      }, 900);
    });
  }

  // Act 4: Interactive Memnos Desktop (Channels, Handles, Owner & Brief) + Toast feedback
  const deskState = {
    channels: [
      { name: "#payments-sync", active: true, members: 3, desc: "Active migration and replay tests" },
      { name: "#release-ops", active: true, members: 2, desc: "Release sign-off and cutover checks" },
      { name: "#legacy-v1", active: false, members: 0, desc: "Archived Q1 schema cleanup" },
    ],
    handles: [
      { name: "@claude-code", machine: "laptop", channels: ["#payments-sync", "#release-ops"] },
      { name: "@gemini", machine: "workspace", channels: ["#payments-sync", "#release-ops"] },
      { name: "@codex-ci", machine: "remote server", channels: ["#payments-sync"] },
    ],
    ownerLog: [
      { who: "Memnos Morning Brief", text: "3 tasks completed overnight across Claude Code, Gemini, and Codex. 42/42 tests green. 0 file collisions." },
    ],
    filterActiveOnly: true,
    tab: "channels",
  };

  let toastTimer = null;
  function showDeskToast(msg) {
    const el = document.getElementById("filmDeskToast");
    if (!el) return;
    el.textContent = msg;
    el.classList.add("show");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.remove("show"), 3200);
  }

  function renderFilmDesktop() {
    const body = document.getElementById("filmDeskBody");
    if (!body) return;
    document.querySelectorAll(".film-desk-tab").forEach((t) => {
      t.classList.toggle("active", t.getAttribute("data-desk-tab") === deskState.tab);
    });

    if (deskState.tab === "channels") {
      const shown = deskState.filterActiveOnly
        ? deskState.channels.filter((c) => c.active)
        : deskState.channels;
      body.innerHTML = `
        <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px;">
          <span class="mono" style="font-size:11.5px;color:#a5a5b8;">Showing ${shown.length} of ${deskState.channels.length} channels</span>
          <button type="button" class="film-mini-btn" id="toggleActiveFilter">${deskState.filterActiveOnly ? "Show archived too" : "Active only"}</button>
        </div>
        <div style="display:flex;flex-direction:column;gap:8px;">
          ${shown
            .map(
              (c) => `
            <div class="film-desk-row">
              <div>
                <div style="font-weight:600;color:#ffffff;">${c.name} <span class="mono" style="font-size:11px;color:${c.active ? "#34d399" : "#77778c"};font-weight:400;">· ${c.active ? c.members + " handles" : "idle"}</span></div>
                <div style="font-size:12px;color:#a5a5b8;">${c.desc}</div>
              </div>
              ${
                c.name !== "#payments-sync"
                  ? `<button type="button" class="film-mini-btn danger" data-del-ch="${c.name}">Delete</button>`
                  : `<span class="mono" style="font-size:11px;color:#a78bfa;">active</span>`
              }
            </div>`
            )
            .join("")}
        </div>
      `;
      const fBtn = document.getElementById("toggleActiveFilter");
      if (fBtn) {
        fBtn.addEventListener("click", () => {
          softClick(520);
          userOverrodeDeskTab = true;
          deskState.filterActiveOnly = !deskState.filterActiveOnly;
          renderFilmDesktop();
        });
      }
      body.querySelectorAll("[data-del-ch]").forEach((btn) => {
        btn.addEventListener("click", () => {
          softClick(440);
          userOverrodeDeskTab = true;
          const target = btn.getAttribute("data-del-ch");
          deskState.channels = deskState.channels.filter((c) => c.name !== target);
          deskState.handles.forEach((h) => {
            h.channels = h.channels.filter((ch) => ch !== target);
          });
          showDeskToast(`Deleted channel ${target} across all connected handles.`);
          renderFilmDesktop();
        });
      });
    } else if (deskState.tab === "handles") {
      body.innerHTML = `
        <div style="display:flex;flex-direction:column;gap:8px;">
          ${deskState.handles
            .map((h) => {
              const inPay = h.channels.includes("#payments-sync");
              return `
              <div class="film-desk-row">
                <div>
                  <div style="font-weight:600;color:#ffffff;">${h.name} <span class="mono" style="font-size:11px;color:#77778c;font-weight:400;">· ${h.machine}</span></div>
                  <div class="mono" style="font-size:11.5px;color:#a78bfa;margin-top:2px;">${h.channels.length ? h.channels.join("  ") : "no active channel subscriptions"}</div>
                </div>
                <button type="button" class="film-mini-btn ${inPay ? "danger" : "primary"}" data-toggle-handle="${h.name}">
                  ${inPay ? "Unregister #payments-sync" : "Re-subscribe"}
                </button>
              </div>`;
            })
            .join("")}
        </div>
      `;
      body.querySelectorAll("[data-toggle-handle]").forEach((btn) => {
        btn.addEventListener("click", () => {
          softClick(520);
          userOverrodeDeskTab = true;
          const name = btn.getAttribute("data-toggle-handle");
          const h = deskState.handles.find((x) => x.name === name);
          if (!h) return;
          if (h.channels.includes("#payments-sync")) {
            h.channels = h.channels.filter((c) => c !== "#payments-sync");
            showDeskToast(`Unregistered ${name} from #payments-sync.`);
          } else {
            h.channels.unshift("#payments-sync");
            showDeskToast(`Re-subscribed ${name} to #payments-sync.`);
          }
          renderFilmDesktop();
        });
      });
    } else {
      body.innerHTML = `
        <div style="display:flex;flex-direction:column;gap:8px;margin-bottom:10px;">
          ${deskState.ownerLog
            .map(
              (m) => `
            <div class="film-desk-row" style="flex-direction:column;align-items:flex-start;gap:3px;">
              <strong style="font-size:12px;color:#a78bfa;">${m.who}</strong>
              <span style="font-size:12.5px;color:#e6e6f0;line-height:1.45;">${m.text}</span>
            </div>`
            )
            .join("")}
        </div>
        <div style="display:flex;gap:8px;flex-wrap:wrap;">
          <button type="button" class="film-mini-btn primary" id="ownerHoldBtn">Send owner override: Hold deploy</button>
          <button type="button" class="film-mini-btn" id="ownerAskBtn">Ask Memnos: What changed?</button>
        </div>
      `;
      const holdBtn = document.getElementById("ownerHoldBtn");
      const askBtn = document.getElementById("ownerAskBtn");
      if (holdBtn) {
        holdBtn.addEventListener("click", () => {
          softClick(660);
          userOverrodeDeskTab = true;
          deskState.ownerLog.push({
            who: "You (Owner -> #payments-sync)",
            text: "Hold production deploy until 10:00 AM. Delivered immediately to @claude-code, @gemini, and @codex-ci.",
          });
          showDeskToast("Owner override delivered to all 3 handles.");
          renderFilmDesktop();
        });
      }
      if (askBtn) {
        askBtn.addEventListener("click", () => {
          softClick(580);
          userOverrodeDeskTab = true;
          deskState.ownerLog.push({
            who: "Ask Memnos",
            text: "1 rule retired (webhook retry backoff -> 30s), 1 fix saved by @gemini, 42/42 tests verified by @codex-ci.",
          });
          renderFilmDesktop();
        });
      }
    }
  }

  function switchFilmDeskTab(tab, isUser) {
    if (isUser) {
      softClick(500);
      userOverrodeDeskTab = true;
    }
    if (deskState.tab === tab) return;
    deskState.tab = tab;
    renderFilmDesktop();
  }

  document.querySelectorAll(".film-desk-tab").forEach((btn) => {
    btn.addEventListener("click", () => switchFilmDeskTab(btn.getAttribute("data-desk-tab"), true));
  });

  function loop() {
    if (playing) render();
    requestAnimationFrame(loop);
  }

  renderFilmDesktop();
  selectAgentInspector("claude", false);
  updateCoordinationStage(1);
  render();
  requestAnimationFrame(loop);
})();
