(() => {
  const METRICS = {
    ws: {
      unit: " MB",
      max: 658.5,
      values: {
        flux: 75.9,
        fluxUi: 92.1,
        nv: 397.5,
        nvFull: 658.5,
      },
    },
    priv: {
      unit: " MB",
      max: 857.3,
      values: {
        flux: 114.2,
        fluxUi: 118.1,
        nv: 490.9,
        nvFull: 857.3,
      },
    },
    cpu: {
      unit: "%",
      max: 0.65,
      values: {
        flux: 0.55,
        fluxUi: 0.61,
        nv: 0.05,
        nvFull: 0.59,
      },
    },
  };

  const formatVal = (v, unit) =>
    unit === "%" ? `${v.toFixed(2)}${unit}` : `${v.toFixed(1)}${unit}`;

  const setMetric = (key) => {
    const m = METRICS[key];
    if (!m) return;
    const map = [
      ["flux", "bar-flux", "val-flux"],
      ["fluxUi", "bar-flux-ui", "val-flux-ui"],
      ["nv", "bar-nv", "val-nv"],
      ["nvFull", "bar-nv-full", "val-nv-full"],
    ];
    for (const [field, barId, valId] of map) {
      const v = m.values[field];
      const bar = document.getElementById(barId);
      const val = document.getElementById(valId);
      if (bar) bar.style.width = `${Math.max(4, (v / m.max) * 100).toFixed(1)}%`;
      if (val) val.textContent = formatVal(v, m.unit);
    }
    document.querySelectorAll(".seg-btn").forEach((btn) => {
      const active = btn.dataset.metric === key;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });
  };

  document.querySelectorAll(".seg-btn").forEach((btn) => {
    btn.addEventListener("click", () => setMetric(btn.dataset.metric));
  });

  // Load real installer metadata (size + SHA-256) emitted by build script
  fetch("downloads/release.json")
    .then((r) => (r.ok ? r.json() : null))
    .then((info) => {
      if (!info) return;
      const sizeEl = document.getElementById("meta-size");
      const hashEl = document.getElementById("sha256-text");
      if (sizeEl && info.size_mb) {
        sizeEl.textContent = `${info.size_mb} MB x64 Installer`;
      }
      if (hashEl && info.sha256) {
        hashEl.textContent = info.sha256;
      }
    })
    .catch(() => {});

  // Copy SHA-256
  const copyBtn = document.getElementById("copy-hash");
  const hashText = document.getElementById("sha256-text");
  if (copyBtn && hashText) {
    copyBtn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(hashText.textContent.trim());
        const prev = copyBtn.textContent;
        copyBtn.textContent = "Copied";
        setTimeout(() => (copyBtn.textContent = prev), 1400);
      } catch {}
    });
  }
  // Pre-Alpha download gate modal
  const gate = document.getElementById("gate-modal");
  const gateAck = document.getElementById("gate-ack");
  const gateProceed = document.getElementById("gate-proceed");
  const gateCancel = document.getElementById("gate-cancel");

  const closeGate = () => {
    if (!gate) return;
    gate.hidden = true;
    if (gateAck) gateAck.checked = false;
    if (gateProceed) {
      gateProceed.classList.add("disabled");
      gateProceed.setAttribute("aria-disabled", "true");
    }
  };

  document.querySelectorAll(".js-gated-dl").forEach((btn) => {
    btn.addEventListener("click", () => {
      if (gate) gate.hidden = false;
    });
  });

  if (gateAck && gateProceed) {
    gateAck.addEventListener("change", () => {
      const ok = gateAck.checked;
      gateProceed.classList.toggle("disabled", !ok);
      gateProceed.setAttribute("aria-disabled", ok ? "false" : "true");
    });
  }
  if (gateProceed) {
    gateProceed.addEventListener("click", (e) => {
      if (gateAck && !gateAck.checked) e.preventDefault();
    });
  }
  if (gateCancel) gateCancel.addEventListener("click", closeGate);
  if (gate) gate.addEventListener("click", (e) => { if (e.target === gate) closeGate(); });
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") closeGate(); });
})();
