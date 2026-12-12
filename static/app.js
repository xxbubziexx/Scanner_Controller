let socket = null;
let currentAppState = null;
let pollingInterval = null;
let availableComPorts = [];
let availableAudioDevices = [];
let availableOutputDevices = [];
let clearedEventTimestamp = 0;
let pendingConfigSaves = 0;
let ignoreWsConfigUntilMs = 0;

async function postConfigUpdate(cfg) {
  pendingConfigSaves += 1;
  try {
    const res = await fetch('/api/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(cfg)
    });
    if (!res.ok) {
      let detail = `HTTP ${res.status}`;
      try {
        const errText = await res.text();
        if (errText) detail = `${detail}: ${errText}`;
      } catch (_) {}
      throw new Error(detail);
    }
    const data = await res.json();
    if (!data || data.status !== "success") {
      throw new Error((data && (data.detail || data.error)) || "Failed to save configuration");
    }
    if (data.config) {
      if (!currentAppState) currentAppState = {};
      currentAppState.config = data.config;
      ignoreWsConfigUntilMs = Date.now() + 500;
    }
    return data.config;
  } finally {
    pendingConfigSaves = Math.max(0, pendingConfigSaves - 1);
  }
}

const STANDARD_BAUDS = [115200, 57600, 38400, 19200, 9600, 4800, 2400];

const PROSCAN_SPECIFIERS = [
  // Date & Time (9)
  { code: "%DT", group: "datetime", desc: "Date & Time", example: "11/21/26 4:30:00 PM" },
  { code: "%D", group: "datetime", desc: "Full Date (MM/DD/YY)", example: "11/21/26" },
  { code: "%TT", group: "datetime", desc: "Time (12h AM/PM)", example: "4:30:00 PM" },
  { code: "%YY", group: "datetime", desc: "Year (4-digit)", example: "2026" },
  { code: "%Y", group: "datetime", desc: "Year (2-digit)", example: "26" },
  { code: "%MM", group: "datetime", desc: "Month Name (Jan..Dec)", example: "Nov" },
  { code: "%M", group: "datetime", desc: "Month Number (01..12)", example: "11" },
  { code: "%DD", group: "datetime", desc: "Day of Month (01..31)", example: "21" },
  { code: "%H", group: "datetime", desc: "Hour (24h 00..23)", example: "16" },
  // Radio & Channel (12)
  { code: "%S", group: "radio", desc: "System Name", example: "St. Francois" },
  { code: "%G", group: "radio", desc: "Department / Group", example: "Central Dispatch" },
  { code: "%C", group: "radio", desc: "Channel Name", example: "Fire: Main 1" },
  { code: "%F", group: "radio", desc: "Frequency (+ DMR Slot)", example: "154.2125" },
  { code: "%TG", group: "radio", desc: "TalkGroup ID (TGID)", example: "1024" },
  { code: "%FT", group: "radio", desc: "TGID if set, else Freq", example: "1024" },
  { code: "%SI", group: "radio", desc: "Site Name", example: "North Simulcast" },
  { code: "%FA", group: "radio", desc: "Favorites List Name", example: "County Fire" },
  { code: "%DE", group: "radio", desc: "Department Alias", example: "Central Dispatch" },
  { code: "%B", group: "radio", desc: "Bank / Group Alias", example: "Central Dispatch" },
  { code: "%L2", group: "radio", desc: "System Alias", example: "St. Francois" },
  { code: "%L1", group: "radio", desc: "Channel Alias", example: "Fire: Main 1" },
  // Signal & Unit ID (8)
  { code: "%T", group: "signal", desc: "Tone (CTCSS/DCS/NAC)", example: "C203.5" },
  { code: "%MD", group: "signal", desc: "Modulation (NFM/P25/AM)", example: "NFM" },
  { code: "%R", group: "signal", desc: "RSSI Signal Level", example: "435" },
  { code: "%U1", group: "signal", desc: "Unit ID / Alpha Alias", example: "Unit 402" },
  { code: "%U2", group: "signal", desc: "Unit ID Number", example: "44021" },
  { code: "%U3", group: "signal", desc: "Unit ID Number Alias", example: "44021" },
  { code: "%TA", group: "signal", desc: "Fire Tone-Out A (Hz)", example: "584.8" },
  { code: "%TB", group: "signal", desc: "Fire Tone-Out B (Hz)", example: "810.2" },
  // Scanner & App (8)
  { code: "%ST", group: "meta", desc: "Scanner Model", example: "BCD436HP" },
  { code: "%P", group: "meta", desc: "Serial COM/TTY Port", example: "5" },
  { code: "%ST1", group: "meta", desc: "Service Type", example: "Fire Dispatch" },
  { code: "%STC", group: "meta", desc: "Service Type Color", example: "Red" },
  { code: "%AC", group: "meta", desc: "Alert LED Color", example: "Blue" },
  { code: "%SC", group: "meta", desc: "Scanner State", example: "Receiving" },
  { code: "%AF1", group: "meta", desc: "Program Directory Path", example: "/opt/scanner-controller" },
  { code: "%AF2", group: "meta", desc: "Program Binary Name", example: "scanner-controller" }
];

const lastTemplateInputId = {
  a: "cfg_filename_template_a",
  b: "cfg_filename_template_b"
};

const cheatsheetState = {
  a: { group: "all", query: "" },
  b: { group: "all", query: "" },
  rec: { group: "all", query: "" }
};

function setActiveTemplateTarget(suffix, inputId) {
  if (lastTemplateInputId[suffix] !== undefined) {
    lastTemplateInputId[suffix] = inputId;
  }
}

function showCheatsheetStatus(statusElId, msg) {
  const el = document.getElementById(statusElId);
  if (!el) return;
  el.textContent = msg;
  el.classList.add("visible");
  if (el._hideTimer) clearTimeout(el._hideTimer);
  el._hideTimer = setTimeout(() => {
    el.classList.remove("visible");
  }, 1800);
}

function toggleCheatsheetDrawer(suffix) {
  const drawer = document.getElementById(`cheatsheetDrawer_${suffix}`);
  if (!drawer) return;
  drawer.open = !drawer.open;
  if (drawer.open) {
    drawer.scrollIntoView({ behavior: "smooth", block: "nearest" });
  }
}

function insertPlaceholderToken(suffix, code) {
  const targetId = lastTemplateInputId[suffix] || `cfg_filename_template_${suffix}`;
  const input = document.getElementById(targetId) || document.getElementById(`cfg_filename_template_${suffix}`);
  if (!input) return;

  const val = input.value || "";
  const start = typeof input.selectionStart === "number" ? input.selectionStart : val.length;
  const end = typeof input.selectionEnd === "number" ? input.selectionEnd : val.length;

  const needsSpaceBefore = start > 0 && val[start - 1] !== " " && val[start - 1] !== "(" && val[start - 1] !== "_" && val[start - 1] !== "-";
  const insertText = needsSpaceBefore ? ` ${code}` : code;
  const updated = val.slice(0, start) + insertText + val.slice(end);
  input.value = updated;

  const caret = start + insertText.length;
  input.focus();
  if (typeof input.setSelectionRange === "function") {
    input.setSelectionRange(caret, caret);
  }

  updateTemplatePreviews();
  const fieldLabel = input.id.includes("tit2") ? "TIT2" : "Filename";
  showCheatsheetStatus(`cheatsheetStatus_${suffix}`, `Inserted ${code} into ${fieldLabel}`);
}

function copyPlaceholderToken(code, statusElId) {
  if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
    navigator.clipboard.writeText(code).then(() => {
      showCheatsheetStatus(statusElId, `Copied ${code}`);
    }).catch(() => {
      showCheatsheetStatus(statusElId, `Token: ${code}`);
    });
  } else {
    showCheatsheetStatus(statusElId, `Token: ${code}`);
  }
}

function renderCheatsheetGrid(scope) {
  const gridId = scope === "rec" ? "specifiersGrid" : `specifiersGrid_${scope}`;
  const grid = document.getElementById(gridId);
  if (!grid) return;

  const st = cheatsheetState[scope] || { group: "all", query: "" };
  const q = st.query.trim().toLowerCase();

  const filtered = PROSCAN_SPECIFIERS.filter(item => {
    if (st.group !== "all" && item.group !== st.group) return false;
    if (!q) return true;
    return item.code.toLowerCase().includes(q)
      || item.desc.toLowerCase().includes(q)
      || item.example.toLowerCase().includes(q);
  });

  const fragment = document.createDocumentFragment();
  if (filtered.length === 0) {
    const emptyEl = document.createElement("div");
    emptyEl.className = "spec-empty";
    emptyEl.textContent = "No matching placeholders.";
    fragment.appendChild(emptyEl);
  } else {
    for (const s of filtered) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "spec-item";
      btn.title = scope === "rec" ? `Click to copy ${s.code}` : `Click to insert ${s.code}`;
      btn.addEventListener("click", () => {
        if (scope === "rec") {
          copyPlaceholderToken(s.code, "cheatsheetStatus_rec");
        } else {
          insertPlaceholderToken(scope, s.code);
        }
      });

      const topRow = document.createElement("span");
      topRow.className = "spec-top";

      const codeEl = document.createElement("span");
      codeEl.className = "spec-code";
      codeEl.textContent = s.code;

      const exEl = document.createElement("span");
      exEl.className = "spec-example";
      exEl.textContent = s.example;

      topRow.appendChild(codeEl);
      topRow.appendChild(exEl);

      const descEl = document.createElement("span");
      descEl.className = "spec-desc";
      descEl.textContent = s.desc;

      btn.appendChild(topRow);
      btn.appendChild(descEl);
      fragment.appendChild(btn);
    }
  }

  grid.replaceChildren(fragment);
}

function setCheatsheetGroup(scope, group, btnEl) {
  if (!cheatsheetState[scope]) return;
  cheatsheetState[scope].group = group;
  if (btnEl && btnEl.parentElement) {
    btnEl.parentElement.querySelectorAll(".spec-filter-btn").forEach(b => b.classList.remove("active"));
    btnEl.classList.add("active");
  }
  renderCheatsheetGrid(scope);
}

function filterCheatsheet(scope, query) {
  if (!cheatsheetState[scope]) return;
  cheatsheetState[scope].query = query || "";
  renderCheatsheetGrid(scope);
}

function renderSpecifiersReference() {
  renderCheatsheetGrid("a");
  renderCheatsheetGrid("b");
  renderCheatsheetGrid("rec");
}

function switchSettingsTab(tabKey) {
  document.querySelectorAll(".settings-tab-btn").forEach(btn => {
    btn.classList.toggle("active", btn.dataset.tab === tabKey);
  });
  document.querySelectorAll(".settings-tab-pane").forEach(pane => {
    pane.classList.toggle("active", pane.id === `tabPane_${tabKey}`);
  });
}

function syncSettingsEnablePill(suffix) {
  const chk = document.getElementById(`cfg_enabled_${suffix}`);
  const pill = document.getElementById(`tabPill${suffix.toUpperCase()}`);
  if (!chk || !pill) return;
  const enabled = chk.checked;
  pill.innerText = enabled ? "ON" : "OFF";
  pill.classList.toggle("off", !enabled);
}

function formatPreviewTemplate(tpl, scannerLabel, forFilename) {
  if (!tpl) return "";
  const isB = scannerLabel === "b";
  const sys = isB ? "County Simulcast" : "St. Francois";
  const dept = isB ? "Sheriff Primary" : "Central Dispatch";
  const chan = isB ? "SO Dispatch 1" : "Fire: Main 1";
  const freq = isB ? "156.1500" : "154.2125";
  const tgid = isB ? "1024" : "";
  const ft = tgid || freq;
  const tone = isB ? "C192.8" : "C203.5";
  const model = isB ? "BCD996P2" : "BCD436HP";
  const port = isB ? "6" : "5";

  // Exact ProScan Engine A replacement order matching sc-metadata/src/formatters.rs:72-110
  const replacements = [
    ["%FT", ft],
    ["%TG", tgid],
    ["%L2", sys],
    ["%L1", chan],
    ["%ST1", isB ? "Law Dispatch" : "Fire Dispatch"],
    ["%STC", "Red"],
    ["%AC", "Blue"],
    ["%SC", "Receiving"],
    ["%ST", model],
    ["%DD", "21"],
    ["%DT", "11/21/26 4:30:00 PM"],
    ["%TT", "4:30:00 PM"],
    ["%H", "16"],
    ["%MM", "Nov"],
    ["%YY", "2026"],
    ["%AF1", "/opt/scanner-controller"],
    ["%AF2", "scanner-controller"],
    ["%FA", "County Fire"],
    ["%SI", "North Simulcast"],
    ["%S", sys],
    ["%G", dept],
    ["%B", dept],
    ["%DE", dept],
    ["%C", chan],
    ["%F", freq],
    ["%TA", "584.8"],
    ["%TB", "810.2"],
    ["%T", tone],
    ["%MD", "NFM"],
    ["%R", "435"],
    ["%U1", "Unit 402"],
    ["%U2", "44021"],
    ["%U3", "44021"],
    ["%P", port],
    ["%D", "11/21/26"],
    ["%M", "11"],
    ["%Y", "26"]
  ];

  let result = tpl;
  for (const [spec, val] of replacements) {
    result = result.split(spec).join(val);
  }
  if (forFilename) {
    result = result.replace(/[\/\\:]/g, "-").trim().replace(/\.+$/, "");
    if (!result) return "No Custom Formatters Specified";
  }
  return result;
}

function applyTemplatePreset(suffix, fnPattern, tit2Pattern) {
  const fnInput = document.getElementById(`cfg_filename_template_${suffix}`);
  const tit2Input = document.getElementById(`cfg_tit2_template_${suffix}`);
  if (fnInput) fnInput.value = fnPattern;
  if (tit2Input) tit2Input.value = tit2Pattern;
  updateTemplatePreviews();
}

function updateTemplatePreviews() {
  const fmtSel = document.getElementById("cfg_feeder_format");
  const ext = (fmtSel && fmtSel.value === "MP3") ? ".mp3" : ".wav";

  ["a", "b"].forEach(suffix => {
    const fnInput = document.getElementById(`cfg_filename_template_${suffix}`);
    const tit2Input = document.getElementById(`cfg_tit2_template_${suffix}`);
    const fnPrev = document.getElementById(`preview_fn_${suffix}`);
    const tit2Prev = document.getElementById(`preview_tit2_${suffix}`);

    if (fnInput && fnPrev) {
      const val = fnInput.value.trim() || "%DT - %S - %C (%TG)";
      fnPrev.innerText = `Preview: ${formatPreviewTemplate(val, suffix, true)}${ext}`;
    }
    if (tit2Input && tit2Prev) {
      const val = tit2Input.value.trim() || "%C (%TG)";
      tit2Prev.innerText = `TIT2: ${formatPreviewTemplate(val, suffix, false)}`;
    }
  });
}

function loadAvailableComPorts(callback, preserveSelection = false) {
  fetch('/api/ports/available')
    .then(res => res.json())
    .then(data => {
      if (data.status === "success") {
        availableComPorts = data.ports || [];
        populateComPortDropdowns(preserveSelection);
        if (callback) callback();
      }
    })
    .catch(err => console.error("Failed to load available COM ports:", err));
}

function populateComPortDropdowns(preserveSelection = false) {
  const selA = document.getElementById("cfg_port_a");
  const selB = document.getElementById("cfg_port_b");
  if (!selA || !selB) return;

  const prevHadA = selA.options.length > 0;
  const prevValA = prevHadA ? selA.value : null;
  const prevHadB = selB.options.length > 0;
  const prevValB = prevHadB ? selB.value : null;

  function buildOptions(currentVal) {
    let html = `<option value="NONE" ${currentVal === "NONE" ? "selected" : ""}>NONE (Unassigned)</option>`;
    if (availableComPorts.length > 0) {
      availableComPorts.forEach(p => {
        const selected = (p.device === currentVal) ? "selected" : "";
        html += `<option value="${p.device}" ${selected}>${p.label}</option>`;
      });
    }
    if (currentVal && !availableComPorts.some(p => p.device === currentVal) && currentVal !== "NONE" && currentVal !== "CUSTOM") {
      html = `<option value="${currentVal}" selected>${currentVal} (Configured)</option>` + html;
    }
    html += `<option value="CUSTOM">Manual / Custom Port...</option>`;
    return html;
  }

  const curA = currentAppState && currentAppState.config ? currentAppState.config.scanner_a.port : "NONE";
  const curB = currentAppState && currentAppState.config ? currentAppState.config.scanner_b.port : "NONE";

  const targetA = (preserveSelection && prevHadA && prevValA) ? prevValA : curA;
  const targetB = (preserveSelection && prevHadB && prevValB) ? prevValB : curB;

  selA.innerHTML = buildOptions(targetA);
  selB.innerHTML = buildOptions(targetB);
  if (preserveSelection && prevHadA && prevValA && [...selA.options].some(o => o.value === prevValA)) {
    selA.value = prevValA;
  }
  if (preserveSelection && prevHadB && prevValB && [...selB.options].some(o => o.value === prevValB)) {
    selB.value = prevValB;
  }

  selA.onchange = () => handlePortSelectChange('a');
  selB.onchange = () => handlePortSelectChange('b');
}

function handlePortSelectChange(suffix) {
  const sel = document.getElementById(`cfg_port_${suffix}`);
  const customInput = document.getElementById(`cfg_custom_port_${suffix}`);
  if (!sel || !customInput) return;

  if (sel.value === "CUSTOM") {
    customInput.style.display = "block";
    customInput.focus();
  } else {
    customInput.style.display = "none";
  }
}

function toggleConnectionModeUI(suffix) {
  const modeSel = document.getElementById(`cfg_mode_${suffix}`);
  const portSel = document.getElementById(`cfg_port_${suffix}`);
  const customInput = document.getElementById(`cfg_custom_port_${suffix}`);
  const lbl = document.getElementById(`lbl_port_${suffix}`);
  if (!modeSel) return;

  if (modeSel.value === "IP") {
    if (lbl) lbl.innerText = "IP Address / Hostname";
    if (portSel) portSel.style.display = "none";
    if (customInput) {
      customInput.style.display = "block";
      customInput.placeholder = "e.g. 192.168.1.50:5000";
    }
  } else {
    if (lbl) lbl.innerText = "Available COM Port";
    if (portSel) portSel.style.display = "block";
    handlePortSelectChange(suffix);
  }
}

function refreshComPorts() {
  loadAvailableComPorts(() => {
    alert(`Refreshed available COM ports!\nFound ${availableComPorts.length} port(s):\n` +
          availableComPorts.map(p => `- ${p.device} (${p.description})`).join('\n'));
  });
}

function populateBaudDropdown(suffix, selectedBaud) {
  const baudSel = document.getElementById(`cfg_baud_${suffix}`);
  if (!baudSel) return;
  let baudHtml = "";
  STANDARD_BAUDS.forEach(b => {
    baudHtml += `<option value="${b}">${b}</option>`;
  });
  baudSel.innerHTML = baudHtml;
  const val = Number(selectedBaud) || 115200;
  baudSel.value = STANDARD_BAUDS.includes(val) ? String(val) : "115200";
}

function connectWebSocket() {
  const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const wsUrl = `${protocol}//${window.location.host}/ws`;

  try {
    socket = new WebSocket(wsUrl);

    socket.onopen = function () {
      console.log("WebSocket connected to Uniden Sync Server");
      stopPollingFallback();
    };

    socket.onmessage = function (event) {
      const data = JSON.parse(event.data);
      if ((pendingConfigSaves > 0 || Date.now() < ignoreWsConfigUntilMs) && currentAppState && currentAppState.config) {
        data.config = currentAppState.config;
      }
      currentAppState = data;
      renderUI(data);
    };

    socket.onclose = function () {
      console.warn("WebSocket disconnected. Falling back to HTTP REST polling...");
      startPollingFallback();
      setTimeout(connectWebSocket, 3000);
    };

    socket.onerror = function (err) {
      console.error("WebSocket error:", err);
      startPollingFallback();
    };
  } catch (e) {
    console.error("Failed to establish WebSocket:", e);
    startPollingFallback();
  }
}

function startPollingFallback() {
  if (!pollingInterval) {
    pollingInterval = setInterval(fetchStateViaHTTP, 300);
  }
}

function stopPollingFallback() {
  if (pollingInterval) {
    clearInterval(pollingInterval);
    pollingInterval = null;
  }
}

function fetchStateViaHTTP() {
  fetch('/api/state')
    .then(res => res.json())
    .then(data => {
      if ((pendingConfigSaves > 0 || Date.now() < ignoreWsConfigUntilMs) && currentAppState && currentAppState.config) {
        data.config = currentAppState.config;
      }
      currentAppState = data;
      renderUI(data);
    })
    .catch(err => {
      console.warn("HTTP state fetch failed:", err);
    });
}

function renderUI(state) {
  if (!state) return;

  const scA = state.scanner_a || {};
  const scB = state.scanner_b || {};
  const cfg = state.config || {};
  const events = state.event_log || [];
  const levels = state.audio_levels || { scanner_a: 0, scanner_b: 0 };
  const activeExclusions = state.active_exclusions || {};

  const enabledA = !(cfg.scanner_a && cfg.scanner_a.enabled === false);
  const enabledB = !(cfg.scanner_b && cfg.scanner_b.enabled === false);

  // 1. Master Sync & Record Toggles
  const syncToggle = document.getElementById("masterSyncToggle");
  if (syncToggle && cfg.sync) {
    syncToggle.checked = cfg.sync.enable_sync;
  }

  const recordToggle = document.getElementById("masterRecordToggle");
  const recordingEnabled = cfg.feeder ? cfg.feeder.enable_feeder !== false : true;
  if (recordToggle) {
    recordToggle.checked = recordingEnabled;
  }

  // Global Recording Status Badge + Document Title Indicator
  const recA = recordingEnabled && enabledA && cfg.scanner_a && cfg.scanner_a.audio_enabled && scA.receiving && !scA.avoided;
  const recB = recordingEnabled && enabledB && cfg.scanner_b && cfg.scanner_b.audio_enabled && scB.receiving && !scB.avoided;
  const globalRecBadge = document.getElementById("globalRecBadge");
  if (globalRecBadge) {
    if (!recordingEnabled) {
      globalRecBadge.className = "rec-badge rec-off";
      globalRecBadge.innerText = "REC DISABLED";
      document.title = "Uniden Scanner Mutual Exclusion Controller";
    } else if (recA || recB) {
      globalRecBadge.className = "rec-badge rec-active";
      globalRecBadge.innerText = "REC ACTIVE";
      document.title = "[REC] Uniden Scanner Mutual Exclusion Controller";
    } else {
      globalRecBadge.className = "rec-badge rec-on";
      globalRecBadge.innerText = "REC STANDBY";
      document.title = "Uniden Scanner Mutual Exclusion Controller";
    }
  }

  // 2. Mutual Exclusion Panel State
  const engineStatusEl = document.getElementById("engineModeStatus");
  if (engineStatusEl) {
    if (enabledA && enabledB) {
      engineStatusEl.className = "engine-status active";
      engineStatusEl.innerText = "Dual-Radio Active";
    } else if (enabledA || enabledB) {
      engineStatusEl.className = "engine-status standby";
      engineStatusEl.innerText = "Single-Radio — Exclusion Standby";
    } else {
      engineStatusEl.className = "engine-status off";
      engineStatusEl.innerText = "All Scanners Disabled";
    }
  }

  if (cfg.sync) {
    const exclEl = document.getElementById("exclusionModeSelect");
    const prioEl = document.getElementById("priorityModeSelect");
    const primEl = document.getElementById("primaryScannerSelect");
    const hangEl = document.getElementById("hangTimeInput");
    const autoRelEl = document.getElementById("autoReleaseInput");

    if (exclEl && document.activeElement !== exclEl) exclEl.value = cfg.sync.exclusion_mode;
    if (prioEl && document.activeElement !== prioEl) prioEl.value = cfg.sync.priority_mode;
    if (primEl && document.activeElement !== primEl) primEl.value = cfg.sync.primary_scanner_id;
    if (hangEl && document.activeElement !== hangEl) hangEl.value = cfg.sync.hang_time_seconds ?? 2.0;
    if (autoRelEl && document.activeElement !== autoRelEl) autoRelEl.value = cfg.sync.auto_release_seconds ?? 30.0;
  }

  // 3. Active Holds Bar
  renderActiveHolds(activeExclusions);

  // 4. Loopback Monitor Panel
  if (cfg.audio_loopback) {
    const lbToggle = document.getElementById("loopbackEnabledToggle");
    const lbPan = document.getElementById("loopbackPanSelect");
    const lbVol = document.getElementById("loopbackVolumeSlider");
    const lbVolLbl = document.getElementById("loopbackVolumeLabel");
    const lbOut = document.getElementById("loopbackOutputSelect");

    if (lbToggle && document.activeElement !== lbToggle) {
      lbToggle.checked = cfg.audio_loopback.enabled !== false;
    }
    if (lbPan && document.activeElement !== lbPan) {
      lbPan.value = cfg.audio_loopback.pan_mode || "STEREO_SPLIT";
    }
    const pct = Math.round((cfg.audio_loopback.volume ?? 0.8) * 100);
    if (lbVol && document.activeElement !== lbVol) {
      lbVol.value = pct;
      if (lbVolLbl) lbVolLbl.innerText = `${pct}%`;
    }
    if (lbOut && document.activeElement !== lbOut) {
      selectDeviceOptionByNameOrIndex(
        lbOut,
        cfg.audio_loopback.output_device_name,
        cfg.audio_loopback.output_device_index,
        ""
      );
    }
  }

  // 5. Render Scanner A & B Cards
  renderScannerCard("A", scA, cfg.scanner_a || {}, recordingEnabled, levels.scanner_a || 0);
  renderScannerCard("B", scB, cfg.scanner_b || {}, recordingEnabled, levels.scanner_b || 0);

  // 6. Render Event Log Table
  renderLogTable(events);
}

function renderActiveHolds(activeExclusions) {
  const bar = document.getElementById("activeExclusionsBar");
  if (!bar) return;
  const keys = Object.keys(activeExclusions || {});
  if (keys.length === 0) {
    bar.innerHTML = `
      <span style="color: var(--text-muted); font-weight: 600;">Active Holds:</span>
      <span style="color: var(--text-dim);">None — Both scanners free</span>
    `;
    return;
  }

  const pills = keys.map(k => {
    const entry = activeExclusions[k];
    const owner = (entry.owner || "").toUpperCase();
    return `<span class="hold-pill">${k} (${owner})</span>`;
  }).join("");

  bar.innerHTML = `<span style="color: var(--text-muted); font-weight: 600;">Active Holds (${keys.length}):</span> ${pills}`;
}

function renderLcdMirror(containerEl, displayLines) {
  const densityClass = displayLines.length <= 6
    ? "lcd-density-dma"
    : (displayLines.length <= 10 ? "lcd-density-mid" : "lcd-density-hp");
  containerEl.classList.remove("lcd-density-dma", "lcd-density-mid", "lcd-density-hp");
  containerEl.classList.add(densityClass);

  const key = JSON.stringify(displayLines);
  if (containerEl.dataset.lastLcdKey === key) {
    return;
  }
  containerEl.dataset.lastLcdKey = key;

  const fragment = document.createDocumentFragment();

  for (let rowIdx = 0; rowIdx < displayLines.length; rowIdx += 1) {
    const line = displayLines[rowIdx];
    const text = typeof line.text === "string" ? line.text : "";
    const mode = typeof line.mode === "string" ? line.mode : "";

    const rowEl = document.createElement("div");
    rowEl.className = "lcd-row";
    if (line.large) {
      rowEl.classList.add("lcd-row-large");
    }
    if (line.underline_divider) {
      rowEl.classList.add("lcd-row-divider");
    }
    if (densityClass === "lcd-density-dma" && rowIdx === 4 && /^S\d:/.test(text.trim())) {
      rowEl.classList.add("lcd-row-qk-sep");
    }

    if (!mode) {
      const clean = text.trimEnd();
      rowEl.textContent = clean.length > 0 ? clean : "\u00A0";
    } else {
      let effectiveLen = Math.max(text.length, mode.length);
      while (effectiveLen > 0) {
        const tc = effectiveLen <= text.length ? text[effectiveLen - 1] : " ";
        const mc = effectiveLen <= mode.length ? mode[effectiveLen - 1] : " ";
        if (tc === " " && mc !== "*" && mc !== "#" && mc !== "_") {
          effectiveLen -= 1;
        } else {
          break;
        }
      }

      if (effectiveLen === 0) {
        rowEl.textContent = "\u00A0";
      } else {
        let runText = "";
        let runCls = null;
        const flushRun = () => {
          if (!runText) return;
          if (runCls) {
            const span = document.createElement("span");
            span.className = runCls;
            span.textContent = runText;
            rowEl.appendChild(span);
          } else {
            rowEl.appendChild(document.createTextNode(runText));
          }
          runText = "";
        };

        for (let i = 0; i < effectiveLen; i += 1) {
          const ch = i < text.length ? text[i] : " ";
          const m = i < mode.length ? mode[i] : " ";
          let cls = "";
          if (m === "*") cls = "lcd-inv";
          else if (m === "#") cls = "lcd-inv-ul";
          else if (m === "_") cls = "lcd-ul";

          if (runCls !== null && cls !== runCls) {
            flushRun();
          }
          runCls = cls;
          runText += ch;
        }
        flushRun();
      }
    }

    fragment.appendChild(rowEl);
  }

  containerEl.replaceChildren(fragment);
}

function renderScannerCard(suffix, data, scannerCfg, masterRecordEnabled, audioLevelPct) {
  const card = document.getElementById(`card${suffix}`);
  const badge = document.getElementById(`badge${suffix}`);
  const statusText = document.getElementById(`statusText${suffix}`);
  const recBadge = document.getElementById(`recBadge${suffix}`);
  const modelBadge = document.getElementById(`cardModelBadge${suffix}`);

  const lcdScreen = document.getElementById(`lcdScreen${suffix}`);
  const lcdFallback = document.getElementById(`lcdFallback${suffix}`);
  const sysEl = document.getElementById(`sys${suffix}`);
  const deptEl = document.getElementById(`dept${suffix}`);
  const chanEl = document.getElementById(`chan${suffix}`);
  const tgidEl = document.getElementById(`tgid${suffix}`);
  const freqEl = document.getElementById(`freq${suffix}`);
  const modEl = document.getElementById(`mod${suffix}`);
  const uidEl = document.getElementById(`uid${suffix}`);
  const rssiContainer = document.getElementById(`rssi${suffix}`);

  const vuBar = document.getElementById(`vuBar${suffix}`);
  const vuPct = document.getElementById(`vuPct${suffix}`);
  const cardEnable = document.getElementById(`cardEnable${suffix}`);
  const cardAudioEnable = document.getElementById(`cardAudioEnable${suffix}`);
  const cardAudioWrap = document.getElementById(`cardAudioWrap${suffix}`);
  const activeBody = document.getElementById(`cardActiveBody${suffix}`);
  const disabledNotice = document.getElementById(`cardDisabledNotice${suffix}`);

  if (!card) return;

  const isDisabled = data.status_line === "DISABLED" || scannerCfg.enabled === false;
  const idleText = isDisabled ? "DISABLED" : (data.connected ? "Scanning..." : "DISCONNECTED");

  if (modelBadge) {
    modelBadge.innerText = isDisabled
      ? "DISABLED"
      : (data.model || (data.connected ? "SCANNER" : "AUTO-DETECT"));
  }

  if (cardEnable && document.activeElement !== cardEnable) {
    cardEnable.checked = scannerCfg.enabled !== false;
  }
  if (cardAudioEnable && document.activeElement !== cardAudioEnable) {
    cardAudioEnable.checked = scannerCfg.audio_enabled !== false;
  }
  if (cardAudioWrap) {
    cardAudioWrap.style.display = isDisabled ? "none" : "";
  }

  if (activeBody) activeBody.style.display = isDisabled ? "none" : "";
  if (disabledNotice) disabledNotice.style.display = isDisabled ? "block" : "none";
  card.style.opacity = isDisabled ? "0.6" : "1";

  const hasLiveLcd = !isDisabled
    && data.connected
    && Array.isArray(data.display_lines)
    && data.display_lines.length > 0;

  if (hasLiveLcd && lcdScreen) {
    lcdScreen.style.display = "flex";
    if (lcdFallback) lcdFallback.style.display = "none";
    renderLcdMirror(lcdScreen, data.display_lines);
  } else {
    if (lcdScreen) {
      lcdScreen.style.display = "none";
      lcdScreen.classList.remove("lcd-density-dma", "lcd-density-mid", "lcd-density-hp");
      lcdScreen.dataset.lastLcdKey = "";
    }
    if (lcdFallback) lcdFallback.style.display = "";
    sysEl.innerText = data.system_name || idleText;
    deptEl.innerText = data.dept_name || "";
    chanEl.innerText = data.channel_name || idleText;
  }
  tgidEl.innerText = data.tgid || "--";
  freqEl.innerText = data.frequency ? `${data.frequency.toFixed(4)} MHz` : "-- MHz";
  modEl.innerText = data.modulation || "NFM";
  if (uidEl) uidEl.innerText = data.unit_id || "--";

  // Per-card REC Badge
  if (recBadge) {
    const canRecord = masterRecordEnabled && !isDisabled && scannerCfg.audio_enabled !== false;
    if (!canRecord) {
      recBadge.className = "rec-badge rec-off";
      recBadge.innerText = "REC OFF";
    } else if (data.receiving && !data.avoided) {
      recBadge.className = "rec-badge rec-active";
      recBadge.innerText = "REC";
    } else {
      recBadge.className = "rec-badge rec-on";
      recBadge.innerText = "REC ON";
    }
  }

  // Live Audio VU Meter
  const clampedLevel = isDisabled ? 0 : Math.max(0, Math.min(100, Number(audioLevelPct) || 0));
  if (vuBar) {
    vuBar.style.width = `${clampedLevel}%`;
    if (clampedLevel >= 85) {
      vuBar.className = "vu-bar-fill vu-peak";
    } else if (clampedLevel >= 60) {
      vuBar.className = "vu-bar-fill vu-warn";
    } else {
      vuBar.className = "vu-bar-fill";
    }
  }
  if (vuPct) {
    vuPct.innerText = `${clampedLevel}%`;
  }

  // State Badges
  if (isDisabled) {
    card.classList.remove("receiving");
    badge.className = "status-badge scanning";
    statusText.innerText = "DISABLED";
  } else if (data.receiving) {
    card.classList.add("receiving");
    badge.className = "status-badge receiving";
    statusText.innerText = "RECEIVING AUDIO";
  } else if (data.avoided) {
    card.classList.remove("receiving");
    badge.className = "status-badge avoided";
    statusText.innerText = "MUTUAL EXCLUDED";
  } else if (data.status_line && data.status_line.startsWith("HOLD")) {
    card.classList.remove("receiving");
    badge.className = "status-badge holding";
    statusText.innerText = "CHANNEL HOLD";
  } else if (data.status_line && data.status_line.includes("NO PORT")) {
    card.classList.remove("receiving");
    badge.className = "status-badge scanning";
    statusText.innerText = "OFFLINE (NO PORT)";
  } else if (!data.connected) {
    card.classList.remove("receiving");
    badge.className = "status-badge scanning";
    statusText.innerText = "DISCONNECTED";
  } else {
    card.classList.remove("receiving");
    badge.className = "status-badge scanning";
    statusText.innerText = "SCANNING";
  }

  // RSSI Bars
  if (rssiContainer) {
    const bars = rssiContainer.querySelectorAll(".rssi-bar");
    const level = isDisabled ? 0 : (data.rssi || (data.receiving ? 4 : 0));
    bars.forEach((bar, idx) => {
      if (idx < level) {
        bar.classList.add("active");
      } else {
        bar.classList.remove("active");
      }
    });
  }
}

function clearLogView() {
  if (currentAppState && currentAppState.event_log && currentAppState.event_log.length > 0) {
    const maxTs = Math.max(...currentAppState.event_log.map(e => Number(e.timestamp) || 0));
    clearedEventTimestamp = maxTs;
    renderLogTable(currentAppState.event_log);
  }
}

function renderLogTable(events) {
  const body = document.getElementById("logTableBody");
  const countEl = document.getElementById("logCount");

  if (!body) return;

  const filtered = (events || []).filter(e => (Number(e.timestamp) || 0) > clearedEventTimestamp);

  if (filtered.length === 0) {
    body.innerHTML = `<tr><td colspan="6" style="text-align: center; color: var(--text-dim); padding: 20px;">No mutual exclusion events recorded yet.</td></tr>`;
    if (countEl) countEl.innerText = "0 events recorded";
    return;
  }

  if (countEl) countEl.innerText = `${filtered.length} events recorded`;

  let html = "";
  filtered.forEach(e => {
    html += `
      <tr>
        <td class="log-time">${e.time_str}</td>
        <td><strong style="color: var(--cyan-accent);">${e.primary_id.toUpperCase()}</strong></td>
        <td><strong style="color: var(--violet-accent);">${e.target_id.toUpperCase()}</strong></td>
        <td><code style="color: #ffffff;">${e.tgid || e.freq}</code></td>
        <td>${e.channel}</td>
        <td class="log-reason">${e.reason}</td>
      </tr>
    `;
  });

  body.innerHTML = html;
}

function openAutoDetectModal() {
  const modal = document.getElementById("autoDetectModal");
  if (modal) modal.classList.add("active");
  runAutoDetect();
}

function closeAutoDetectModal() {
  const modal = document.getElementById("autoDetectModal");
  if (modal) modal.classList.remove("active");
}

function runAutoDetect() {
  const body = document.getElementById("autoDetectTableBody");
  const btn = document.getElementById("btnRunAutoDetect");
  if (btn) btn.innerText = "Scanning...";

  if (body) {
    body.innerHTML = `<tr><td colspan="5" style="text-align: center; color: var(--text-dim); padding: 20px;">Probing COM ports at standard baud rates... Please wait.</td></tr>`;
  }

  fetch('/api/ports/detect')
    .then(res => res.json())
    .then(data => {
      if (btn) btn.innerText = "Scan Serial Ports";
      if (data.status === "success") {
        renderAutoDetectGrid(data.ports);
      }
    })
    .catch(err => {
      if (btn) btn.innerText = "Scan Serial Ports";
      if (body) body.innerHTML = `<tr><td colspan="5" style="text-align: center; color: var(--rose-danger); padding: 20px;">Failed to detect ports: ${err}</td></tr>`;
    });
}

function renderAutoDetectGrid(ports) {
  const body = document.getElementById("autoDetectTableBody");
  if (!body) return;

  if (!ports || ports.length === 0) {
    body.innerHTML = `<tr><td colspan="5" style="text-align: center; color: var(--text-dim); padding: 20px;">No serial COM ports found on system.</td></tr>`;
    return;
  }

  let html = "";
  ports.forEach(p => {
    let statusClass = "color: var(--emerald-recv);";
    if (p.status.includes("In Use")) statusClass = "color: var(--amber-avoid);";
    if (p.status.includes("Check Driver")) statusClass = "color: var(--text-dim);";

    let btnHtml = "";
    if (p.status === "Available") {
      btnHtml = `
        <button class="btn btn-outline" style="padding: 4px 10px; font-size: 11px;" onclick="applyAutoDetectedPort('${p.port}', ${p.baud_rate}, '${p.model}', 'scanner_a')">Use Scanner A</button>
        <button class="btn btn-outline" style="padding: 4px 10px; font-size: 11px;" onclick="applyAutoDetectedPort('${p.port}', ${p.baud_rate}, '${p.model}', 'scanner_b')">Use Scanner B</button>
      `;
    } else {
      btnHtml = `<span style="font-size: 11px; color: var(--text-dim);">Active / Busy</span>`;
    }

    html += `
      <tr>
        <td><strong style="color: #ffffff;">${p.port}</strong></td>
        <td><span style="${statusClass} font-weight: 600;">${p.status}</span></td>
        <td><span style="color: var(--cyan-accent); font-weight: 600;">${p.model || 'Unknown Radio'}</span></td>
        <td><code>${p.baud_rate}</code></td>
        <td style="display: flex; gap: 6px;">${btnHtml}</td>
      </tr>
    `;
  });

  body.innerHTML = html;
}

function applyAutoDetectedPort(port, baudRate, detectedModel, targetScannerId) {
  if (!currentAppState || !currentAppState.config) return;

  const cfg = JSON.parse(JSON.stringify(currentAppState.config));
  const target = targetScannerId === 'scanner_a' ? cfg.scanner_a : cfg.scanner_b;

  target.port = port;
  target.enabled = true;
  target.baud_rate = baudRate > 0 ? baudRate : (target.baud_rate || 115200);
  if (detectedModel) target.model = detectedModel;
  target.connection_mode = "SERIAL";

  postConfigUpdate(cfg)
    .then(() => {
      closeAutoDetectModal();
      alert(`Assigned ${port} (${detectedModel || 'Serial'}) to ${targetScannerId.toUpperCase()}!`);
    })
    .catch(err => console.error("Failed to save auto-detected port:", err));
}

function runLANDiscovery() {
  const body = document.getElementById("autoDetectTableBody");
  if (body) {
    body.innerHTML = `<tr><td colspan="5" style="text-align: center; color: var(--text-dim); padding: 20px;">Broadcasting UDP discovery query (SUS,UNIDEN,SCANNER) on port 50536...</td></tr>`;
  }

  fetch('/api/scanners/discover_lan')
    .then(res => res.json())
    .then(data => {
      if (data.status === "success" && data.scanners.length > 0) {
        renderLANDiscoveryGrid(data.scanners);
      } else {
        if (body) body.innerHTML = `<tr><td colspan="5" style="text-align: center; color: var(--text-dim); padding: 20px;">No network IP scanners replied on UDP port 50536.</td></tr>`;
      }
    });
}

function renderLANDiscoveryGrid(scanners) {
  const body = document.getElementById("autoDetectTableBody");
  if (!body) return;

  let html = "";
  scanners.forEach(s => {
    html += `
      <tr>
        <td><strong style="color: var(--cyan-accent);">${s.ip_address}</strong></td>
        <td><span style="color: var(--emerald-recv); font-weight: 600;">UDP Discovered</span></td>
        <td><span style="color: #ffffff; font-weight: 600;">${s.model} (${s.name})</span></td>
        <td><code>UDP 50536</code></td>
        <td style="display: flex; gap: 6px;">
          <button class="btn btn-outline" style="padding: 4px 10px; font-size: 11px;" onclick="applyLANScanner('${s.ip_address}', '${s.model}', 'scanner_a')">Use Scanner A</button>
          <button class="btn btn-outline" style="padding: 4px 10px; font-size: 11px;" onclick="applyLANScanner('${s.ip_address}', '${s.model}', 'scanner_b')">Use Scanner B</button>
        </td>
      </tr>
    `;
  });
  body.innerHTML = html;
}

function applyLANScanner(ipHost, detectedModel, targetScannerId) {
  if (!currentAppState || !currentAppState.config) return;

  const cfg = JSON.parse(JSON.stringify(currentAppState.config));
  const target = targetScannerId === 'scanner_a' ? cfg.scanner_a : cfg.scanner_b;

  target.ip_host = ipHost;
  target.enabled = true;
  target.connection_mode = "IP";
  if (detectedModel) target.model = detectedModel;

  postConfigUpdate(cfg)
    .then(() => {
      closeAutoDetectModal();
      alert(`Assigned IP ${ipHost} to ${targetScannerId.toUpperCase()}!`);
    })
    .catch(err => console.error("Failed to save LAN scanner:", err));
}

function sendSkip(scannerId) {
  if (socket && socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify({ type: "SKIP", scanner_id: scannerId }));
  } else {
    fetch(`/api/skip/${scannerId}`, { method: 'POST' });
  }
}

function toggleMasterSync(enabled) {
  if (socket && socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify({ type: "TOGGLE_SYNC", enabled: enabled }));
  } else if (currentAppState && currentAppState.config) {
    currentAppState.config.sync.enable_sync = enabled;
    fetch('/api/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(currentAppState.config)
    });
  }
}

function toggleMasterRecord(enabled) {
  if (!currentAppState || !currentAppState.config) return;
  const updated = JSON.parse(JSON.stringify(currentAppState.config));
  updated.feeder.enable_feeder = enabled;
  postConfigUpdate(updated).catch(err => console.error("Failed to toggle recording:", err));
}

function toggleCardScannerEnabled(scannerId, enabled) {
  if (!currentAppState || !currentAppState.config) return;
  const updated = JSON.parse(JSON.stringify(currentAppState.config));
  if (scannerId === 'scanner_a') {
    updated.scanner_a.enabled = enabled;
  } else {
    updated.scanner_b.enabled = enabled;
  }
  postConfigUpdate(updated).catch(err => console.error("Failed to toggle scanner:", err));
}

function toggleCardAudioEnabled(scannerId, enabled) {
  if (!currentAppState || !currentAppState.config) return;
  const updated = JSON.parse(JSON.stringify(currentAppState.config));
  if (scannerId === 'scanner_a') {
    updated.scanner_a.audio_enabled = enabled;
  } else {
    updated.scanner_b.audio_enabled = enabled;
  }
  postConfigUpdate(updated).catch(err => console.error("Failed to toggle audio:", err));
}

function previewLoopbackVolume(val) {
  const lbl = document.getElementById("loopbackVolumeLabel");
  if (lbl) lbl.innerText = `${val}%`;
}

function updateLoopbackControls() {
  if (!currentAppState || !currentAppState.config) return;
  const updated = JSON.parse(JSON.stringify(currentAppState.config));
  if (!updated.audio_loopback) {
    updated.audio_loopback = { enabled: true, output_device_index: null, output_device_name: null, volume: 0.8, pan_mode: "STEREO_SPLIT" };
  }

  const lbToggle = document.getElementById("loopbackEnabledToggle");
  const lbOut = document.getElementById("loopbackOutputSelect");
  const lbPan = document.getElementById("loopbackPanSelect");
  const lbVol = document.getElementById("loopbackVolumeSlider");

  if (lbToggle) updated.audio_loopback.enabled = lbToggle.checked;
  if (lbOut) {
    const selOpt = lbOut.options[lbOut.selectedIndex];
    if (lbOut.value === "") {
      updated.audio_loopback.output_device_index = null;
      updated.audio_loopback.output_device_name = null;
    } else if (selOpt && selOpt.dataset.name) {
      updated.audio_loopback.output_device_name = selOpt.dataset.name;
      updated.audio_loopback.output_device_index = lbOut.value.startsWith("NAME:")
        ? null
        : parseInt(lbOut.value, 10);
    }
  }
  if (lbPan) updated.audio_loopback.pan_mode = lbPan.value;
  if (lbVol) updated.audio_loopback.volume = Math.round(parseFloat(lbVol.value)) / 100.0;

  postConfigUpdate(updated).catch(err => console.error("Failed to update loopback controls:", err));
}

function updateEngineRules() {
  const exclMode = document.getElementById("exclusionModeSelect").value;
  const prioMode = document.getElementById("priorityModeSelect").value;
  const primaryId = document.getElementById("primaryScannerSelect").value;
  const hangEl = document.getElementById("hangTimeInput");
  const autoRelEl = document.getElementById("autoReleaseInput");

  if (currentAppState && currentAppState.config) {
    const updated = JSON.parse(JSON.stringify(currentAppState.config));
    updated.sync.exclusion_mode = exclMode;
    updated.sync.priority_mode = prioMode;
    updated.sync.primary_scanner_id = primaryId;
    if (hangEl) {
      const h = parseFloat(hangEl.value);
      if (!isNaN(h) && h >= 0) updated.sync.hang_time_seconds = h;
    }
    if (autoRelEl) {
      const a = parseFloat(autoRelEl.value);
      if (!isNaN(a) && a >= 1) updated.sync.auto_release_seconds = a;
    }

    postConfigUpdate(updated).catch(err => console.error("Failed to update engine rules:", err));
  }
}

function toggleServerHostUI() {
  const modeEl = document.getElementById("cfg_server_host_mode");
  const customEl = document.getElementById("cfg_server_host_custom");
  if (!modeEl || !customEl) return;
  customEl.style.display = modeEl.value === "CUSTOM" ? "block" : "none";
}

function populateSettingsFormFromConfig(cfg) {
  const scA = (currentAppState && currentAppState.scanner_a) || {};
  const scB = (currentAppState && currentAppState.scanner_b) || {};

  const chkA = document.getElementById("cfg_enabled_a");
  const chkB = document.getElementById("cfg_enabled_b");
  if (chkA) chkA.checked = cfg.scanner_a.enabled !== false;
  if (chkB) chkB.checked = cfg.scanner_b.enabled !== false;
  syncSettingsEnablePill('a');
  syncSettingsEnablePill('b');

  const dmA = document.getElementById("cfg_detected_model_a");
  const dmB = document.getElementById("cfg_detected_model_b");
  if (dmA) {
    dmA.innerText = scA.connected && scA.model
      ? `${scA.model} (Auto-detected)`
      : `${cfg.scanner_a.model || 'Auto-detected on connect'}`;
  }
  if (dmB) {
    dmB.innerText = scB.connected && scB.model
      ? `${scB.model} (Auto-detected)`
      : `${cfg.scanner_b.model || 'Auto-detected on connect'}`;
  }

  document.getElementById("cfg_mode_a").value = cfg.scanner_a.connection_mode;
  if (document.getElementById("cfg_lockout_a")) {
    document.getElementById("cfg_lockout_a").value = cfg.scanner_a.lockout_method || "KEYPRESS";
  }

  document.getElementById("cfg_mode_b").value = cfg.scanner_b.connection_mode;
  if (document.getElementById("cfg_lockout_b")) {
    document.getElementById("cfg_lockout_b").value = cfg.scanner_b.lockout_method || "KEYPRESS";
  }

  populateComPortDropdowns(false);
  populateBaudDropdown('a', cfg.scanner_a.baud_rate);
  populateBaudDropdown('b', cfg.scanner_b.baud_rate);

  const portA = cfg.scanner_a.connection_mode === "IP"
    ? (cfg.scanner_a.ip_host || "127.0.0.1")
    : cfg.scanner_a.port;
  const portB = cfg.scanner_b.connection_mode === "IP"
    ? (cfg.scanner_b.ip_host || "127.0.0.1")
    : cfg.scanner_b.port;

  const selA = document.getElementById("cfg_port_a");
  const customA = document.getElementById("cfg_custom_port_a");
  if (cfg.scanner_a.connection_mode === "IP") {
    customA.value = portA;
  } else if ([...selA.options].some(o => o.value === portA)) {
    selA.value = portA;
    customA.style.display = "none";
  } else {
    selA.value = "CUSTOM";
    customA.value = portA;
    customA.style.display = "block";
  }

  const selB = document.getElementById("cfg_port_b");
  const customB = document.getElementById("cfg_custom_port_b");
  if (cfg.scanner_b.connection_mode === "IP") {
    customB.value = portB;
  } else if ([...selB.options].some(o => o.value === portB)) {
    selB.value = portB;
    customB.style.display = "none";
  } else {
    selB.value = "CUSTOM";
    customB.value = portB;
    customB.style.display = "block";
  }

  toggleConnectionModeUI('a');
  toggleConnectionModeUI('b');

  document.getElementById("cfg_filename_template_a").value = cfg.scanner_a.filename_template || "%DT - %S - %C (%TG)";
  document.getElementById("cfg_tit2_template_a").value = cfg.scanner_a.tit2_template || "%C (%TG)";
  document.getElementById("cfg_filename_template_b").value = cfg.scanner_b.filename_template || "%DT - %S - %C (%TG)";
  document.getElementById("cfg_tit2_template_b").value = cfg.scanner_b.tit2_template || "%C (%TG)";

  if (cfg.feeder) {
    const outDirEl = document.getElementById("cfg_output_dir");
    if (outDirEl) outDirEl.value = cfg.feeder.inbox_directory || "";
    document.getElementById("cfg_feeder_format").value = cfg.feeder.audio_format || "MP3";
    document.getElementById("cfg_feeder_sample_rate").value = String(cfg.feeder.sample_rate || 16000);
    document.getElementById("cfg_feeder_proscan_tags").checked = cfg.feeder.enable_proscan_tags !== false;
    document.getElementById("cfg_feeder_sidecar_json").checked = cfg.feeder.enable_sidecar_json !== false;
  }

  const srvHost = (cfg.server && cfg.server.host) ? cfg.server.host : "127.0.0.1";
  const srvPort = (cfg.server && cfg.server.port) ? cfg.server.port : 8080;
  const hostModeEl = document.getElementById("cfg_server_host_mode");
  const hostCustomEl = document.getElementById("cfg_server_host_custom");
  const portEl = document.getElementById("cfg_server_port");
  if (hostModeEl && hostCustomEl) {
    if (srvHost === "127.0.0.1" || srvHost === "0.0.0.0") {
      hostModeEl.value = srvHost;
      hostCustomEl.value = "";
    } else {
      hostModeEl.value = "CUSTOM";
      hostCustomEl.value = srvHost;
    }
    toggleServerHostUI();
  }
  if (portEl) {
    portEl.value = String(srvPort);
  }

  populateAudioDeviceDropdowns(false);
  updateTemplatePreviews();
}

function setSettingsSaveError(msg) {
  const errEl = document.getElementById("settingsSaveError");
  if (!errEl) return;
  if (msg) {
    errEl.innerText = msg;
    errEl.style.display = "block";
  } else {
    errEl.innerText = "";
    errEl.style.display = "none";
  }
}

function openSettingsModal() {
  const modal = document.getElementById("settingsModal");
  if (!modal) return;
  setSettingsSaveError("");
  const saveBtn = document.getElementById("saveSettingsBtn");
  if (saveBtn) {
    saveBtn.disabled = false;
    saveBtn.innerText = "Save & Apply";
  }

  modal.classList.add("active");
  switchSettingsTab("scannerA");

  if (currentAppState && currentAppState.config) {
    populateSettingsFormFromConfig(currentAppState.config);
  } else {
    fetch('/api/config')
      .then(res => res.json())
      .then(cfg => {
        if (!currentAppState) currentAppState = {};
        currentAppState.config = cfg;
        populateSettingsFormFromConfig(cfg);
      })
      .catch(err => setSettingsSaveError(`Failed to load configuration: ${err.message}`));
  }

  // Refresh port & audio device dropdowns in the background without overwriting user template/baud edits
  loadAvailableComPorts(null, true);
  loadAudioDevices(false, true);
}

function closeSettingsModal() {
  const modal = document.getElementById("settingsModal");
  if (modal) modal.classList.remove("active");
}

function getSelectedPortOrHost(suffix) {
  const mode = document.getElementById(`cfg_mode_${suffix}`).value;
  const sel = document.getElementById(`cfg_port_${suffix}`);
  const custom = document.getElementById(`cfg_custom_port_${suffix}`);

  if (mode === "IP") {
    return { isIp: true, value: custom.value.trim() || "127.0.0.1" };
  }
  if (sel.value === "CUSTOM") {
    return { isIp: false, value: custom.value.trim() || "NONE" };
  }
  return { isIp: false, value: sel.value };
}

function extractAudioSelection(selectEl) {
  if (!selectEl) return { enabled: false, index: null, name: null };
  const val = selectEl.value;
  if (val === "DISABLED") {
    return { enabled: false, index: null, name: null };
  }
  if (val === "") {
    return { enabled: true, index: null, name: null };
  }
  const opt = selectEl.options[selectEl.selectedIndex];
  const devName = opt && opt.dataset.name ? opt.dataset.name : null;
  const idx = val.startsWith("NAME:") ? null : parseInt(val, 10);
  return {
    enabled: true,
    index: isNaN(idx) ? null : idx,
    name: devName
  };
}

async function saveConfiguration(event) {
  event.preventDefault();

  if (!currentAppState || !currentAppState.config) {
    setSettingsSaveError("Configuration has not loaded yet. Wait a moment and try again.");
    return;
  }

  setSettingsSaveError("");
  const saveBtn = document.getElementById("saveSettingsBtn");
  if (saveBtn) {
    saveBtn.disabled = true;
    saveBtn.innerText = "Saving...";
  }

  const cfg = JSON.parse(JSON.stringify(currentAppState.config));

  cfg.scanner_a.enabled = document.getElementById("cfg_enabled_a").checked;
  cfg.scanner_a.connection_mode = document.getElementById("cfg_mode_a").value;
  if (document.getElementById("cfg_port_a").options.length > 0) {
    const epA = getSelectedPortOrHost('a');
    if (epA.isIp) {
      cfg.scanner_a.ip_host = epA.value;
    } else {
      cfg.scanner_a.port = epA.value;
    }
  }
  const parsedBaudA = parseInt(document.getElementById("cfg_baud_a").value, 10);
  cfg.scanner_a.baud_rate = Number.isFinite(parsedBaudA) && parsedBaudA > 0
    ? parsedBaudA
    : (cfg.scanner_a.baud_rate || 115200);
  cfg.scanner_a.lockout_method = document.getElementById("cfg_lockout_a").value || cfg.scanner_a.lockout_method || "KEYPRESS";

  cfg.scanner_b.enabled = document.getElementById("cfg_enabled_b").checked;
  cfg.scanner_b.connection_mode = document.getElementById("cfg_mode_b").value;
  if (document.getElementById("cfg_port_b").options.length > 0) {
    const epB = getSelectedPortOrHost('b');
    if (epB.isIp) {
      cfg.scanner_b.ip_host = epB.value;
    } else {
      cfg.scanner_b.port = epB.value;
    }
  }
  const parsedBaudB = parseInt(document.getElementById("cfg_baud_b").value, 10);
  cfg.scanner_b.baud_rate = Number.isFinite(parsedBaudB) && parsedBaudB > 0
    ? parsedBaudB
    : (cfg.scanner_b.baud_rate || 115200);
  cfg.scanner_b.lockout_method = document.getElementById("cfg_lockout_b").value || cfg.scanner_b.lockout_method || "KEYPRESS";

  // Audio Capture Selections (Name-first; skip if dropdown options have not loaded yet)
  const devElA = document.getElementById("cfg_audio_dev_a");
  if (devElA && devElA.options.length > 0) {
    const audA = extractAudioSelection(devElA);
    cfg.scanner_a.audio_enabled = audA.enabled;
    cfg.scanner_a.audio_device_index = audA.index;
    cfg.scanner_a.audio_device_name = audA.name;
  }
  cfg.scanner_a.audio_channel = document.getElementById("cfg_audio_ch_a").value || cfg.scanner_a.audio_channel || "MONO";

  const devElB = document.getElementById("cfg_audio_dev_b");
  if (devElB && devElB.options.length > 0) {
    const audB = extractAudioSelection(devElB);
    cfg.scanner_b.audio_enabled = audB.enabled;
    cfg.scanner_b.audio_device_index = audB.index;
    cfg.scanner_b.audio_device_name = audB.name;
  }
  cfg.scanner_b.audio_channel = document.getElementById("cfg_audio_ch_b").value || cfg.scanner_b.audio_channel || "MONO";

  // Templates
  cfg.scanner_a.filename_template = document.getElementById("cfg_filename_template_a").value.trim() || "%DT - %S - %C (%TG)";
  cfg.scanner_a.tit2_template = document.getElementById("cfg_tit2_template_a").value.trim() || "%C (%TG)";
  cfg.scanner_b.filename_template = document.getElementById("cfg_filename_template_b").value.trim() || "%DT - %S - %C (%TG)";
  cfg.scanner_b.tit2_template = document.getElementById("cfg_tit2_template_b").value.trim() || "%C (%TG)";

  if (cfg.feeder) {
    cfg.feeder.feeder_mode = "DIRECTORY_DROP";
    cfg.feeder.audio_format = document.getElementById("cfg_feeder_format").value || cfg.feeder.audio_format || "MP3";
    const parsedRate = parseInt(document.getElementById("cfg_feeder_sample_rate").value, 10);
    cfg.feeder.sample_rate = Number.isFinite(parsedRate) && parsedRate > 0
      ? parsedRate
      : (cfg.feeder.sample_rate || 16000);
    const outDirEl = document.getElementById("cfg_output_dir");
    if (outDirEl) {
      cfg.feeder.inbox_directory = outDirEl.value.trim();
    }
    cfg.feeder.enable_proscan_tags = document.getElementById("cfg_feeder_proscan_tags").checked;
    cfg.feeder.enable_sidecar_json = document.getElementById("cfg_feeder_sidecar_json").checked;
  }

  const hostModeEl = document.getElementById("cfg_server_host_mode");
  const hostCustomEl = document.getElementById("cfg_server_host_custom");
  const portEl = document.getElementById("cfg_server_port");
  if (hostModeEl && portEl) {
    const chosenHost = hostModeEl.value === "CUSTOM"
      ? (hostCustomEl ? hostCustomEl.value.trim() : "")
      : hostModeEl.value;
    const chosenPort = parseInt(portEl.value, 10);
    if (!chosenHost) {
      setSettingsSaveError("Bind IP address cannot be empty.");
      if (saveBtn) {
        saveBtn.disabled = false;
        saveBtn.innerText = "Save & Apply";
      }
      return;
    }
    if (!Number.isInteger(chosenPort) || chosenPort < 1 || chosenPort > 65535) {
      setSettingsSaveError("Web UI / API Port must be between 1 and 65535.");
      if (saveBtn) {
        saveBtn.disabled = false;
        saveBtn.innerText = "Save & Apply";
      }
      return;
    }
    cfg.server = { host: chosenHost, port: chosenPort };
  }

  try {
    await postConfigUpdate(cfg);
    closeSettingsModal();
  } catch (err) {
    console.error("Failed to save configuration:", err);
    setSettingsSaveError(`Failed to save configuration (${err.message})`);
  } finally {
    if (saveBtn) {
      saveBtn.disabled = false;
      saveBtn.innerText = "Save & Apply";
    }
  }
}

function loadAudioDevices(forceRefresh, preserveSelection = false) {
  const qs = forceRefresh ? "?refresh=true" : "";
  fetch(`/api/audio/devices${qs}`)
    .then(res => res.json())
    .then(data => {
      if (data.status === "success") {
        availableAudioDevices = data.devices || [];
        populateAudioDeviceDropdowns(preserveSelection);
      }
    })
    .catch(err => console.error("Failed to load audio devices:", err));
}

function loadAudioOutputDevices(forceRefresh) {
  const qs = forceRefresh ? "?refresh=true" : "";
  fetch(`/api/audio/output_devices${qs}`)
    .then(res => res.json())
    .then(data => {
      if (data.status === "success") {
        availableOutputDevices = data.devices || [];
        populateAudioOutputDropdown();
        if (forceRefresh) {
          alert(`Refreshed output speakers!\nFound ${availableOutputDevices.length} output device(s).`);
        }
      }
    })
    .catch(err => console.error("Failed to load audio output devices:", err));
}

function escapeHtmlAttr(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/"/g, "&quot;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

function selectDeviceOptionByNameOrIndex(sel, devName, devIdx, defaultVal) {
  if (!sel) return;
  const opts = [...sel.options];
  if (devName) {
    const byName = opts.find(o => o.dataset.name === devName);
    if (byName) {
      sel.value = byName.value;
      return;
    }
  }
  if (devIdx !== null && devIdx !== undefined) {
    const idxStr = String(devIdx);
    if (opts.some(o => o.value === idxStr)) {
      sel.value = idxStr;
      return;
    }
  }
  if (defaultVal !== undefined && opts.some(o => o.value === defaultVal)) {
    sel.value = defaultVal;
  }
}

function populateAudioOutputDropdown() {
  const sel = document.getElementById("loopbackOutputSelect");
  if (!sel) return;

  const lbCfg = (currentAppState && currentAppState.config && currentAppState.config.audio_loopback) || {};
  const curName = lbCfg.output_device_name || null;
  const curIdx = lbCfg.output_device_index;

  let html = `<option value="">Default System Output Speaker</option>`;
  let matchedByName = false;
  availableOutputDevices.forEach(d => {
    const isDef = d.is_default ? " (System Default)" : "";
    if (curName && d.name === curName) matchedByName = true;
    html += `<option value="${d.index}" data-name="${escapeHtmlAttr(d.name)}">[${d.index}] ${escapeHtmlAttr(d.name)}${isDef}</option>`;
  });
  if (curName && !matchedByName) {
    html += `<option value="NAME:${escapeHtmlAttr(curName)}" data-name="${escapeHtmlAttr(curName)}" selected>${escapeHtmlAttr(curName)} (Configured)</option>`;
  }
  sel.innerHTML = html;
  selectDeviceOptionByNameOrIndex(sel, curName, curIdx, "");
}

function populateAudioDeviceDropdowns(preserveSelection = false) {
  const selA = document.getElementById("cfg_audio_dev_a");
  const selB = document.getElementById("cfg_audio_dev_b");
  if (!selA || !selB) return;

  const prevHadA = selA.options.length > 0;
  const prevValA = prevHadA ? selA.value : null;
  const prevHadB = selB.options.length > 0;
  const prevValB = prevHadB ? selB.value : null;

  function buildAudioOptions(curName, curIdx, isEnabled) {
    let html = `<option value="DISABLED" ${!isEnabled ? "selected" : ""}>Disabled / No Audio Capture</option>`;
    html += `<option value="">Default System Audio Input</option>`;
    let matchedByName = false;
    availableAudioDevices.forEach(d => {
      const isDef = d.is_default ? " (System Default)" : "";
      if (curName && d.name === curName) matchedByName = true;
      html += `<option value="${d.index}" data-name="${escapeHtmlAttr(d.name)}">${escapeHtmlAttr(d.name)} (${d.channels} ch)${isDef}</option>`;
    });
    if (curName && !matchedByName) {
      html += `<option value="NAME:${escapeHtmlAttr(curName)}" data-name="${escapeHtmlAttr(curName)}">${escapeHtmlAttr(curName)} (Configured)</option>`;
    }
    return html;
  }

  const cfgA = (currentAppState && currentAppState.config && currentAppState.config.scanner_a) || {};
  const cfgB = (currentAppState && currentAppState.config && currentAppState.config.scanner_b) || {};

  selA.innerHTML = buildAudioOptions(cfgA.audio_device_name, cfgA.audio_device_index, cfgA.audio_enabled !== false);
  selB.innerHTML = buildAudioOptions(cfgB.audio_device_name, cfgB.audio_device_index, cfgB.audio_enabled !== false);

  if (preserveSelection && prevHadA && [...selA.options].some(o => o.value === prevValA)) {
    selA.value = prevValA;
  } else if (cfgA.audio_enabled === false) {
    selA.value = "DISABLED";
  } else {
    selectDeviceOptionByNameOrIndex(selA, cfgA.audio_device_name, cfgA.audio_device_index, "");
  }

  if (preserveSelection && prevHadB && [...selB.options].some(o => o.value === prevValB)) {
    selB.value = prevValB;
  } else if (cfgB.audio_enabled === false) {
    selB.value = "DISABLED";
  } else {
    selectDeviceOptionByNameOrIndex(selB, cfgB.audio_device_name, cfgB.audio_device_index, "");
  }

  if (!preserveSelection) {
    const chA = document.getElementById("cfg_audio_ch_a");
    const chB = document.getElementById("cfg_audio_ch_b");
    if (chA && cfgA.audio_channel) chA.value = cfgA.audio_channel;
    if (chB && cfgB.audio_channel) chB.value = cfgB.audio_channel;
  }
}

window.addEventListener("DOMContentLoaded", () => {
  renderSpecifiersReference();
  connectWebSocket();
  loadAvailableComPorts();
  loadAudioDevices(false);
  loadAudioOutputDevices(false);
});
