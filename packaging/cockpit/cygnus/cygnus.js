/* Cygnus router page for Cockpit.
 *
 * Uses only Cockpit's documented base1 API (cockpit.spawn, cockpit.file).
 * All configuration goes through `cygnusd router ...` run as superuser:
 * the daemon validates, renders and applies (with confirm-or-rollback).
 * Nothing here writes system files directly.
 */
"use strict";

const S = { cfg: null, saved: null, status: null, prev: null, prevT: 0, tab: "overview" };

// ------------------------------------------------------------ helpers
function h(v) {
    return String(v ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}
function $(sel, root) { return (root || document).querySelector(sel); }
function $$(sel, root) { return Array.from((root || document).querySelectorAll(sel)); }
function clone(o) { return JSON.parse(JSON.stringify(o)); }

function toast(msg, bad) {
    const t = $("#toast");
    t.textContent = msg;
    t.className = bad ? "bad" : "";
    t.hidden = false;
    clearTimeout(toast._t);
    toast._t = setTimeout(() => { t.hidden = true; }, bad ? 12000 : 5000);
}

function run(args, input, timeoutMs) {
    // Wrap Cockpit's promise in a native one so every rejection is handled,
    // and time out: a call issued while Cockpit is switching privilege can
    // otherwise hang forever (seen in the browser tests).
    return new Promise((resolve, reject) => {
        const p = cockpit.spawn(["cygnusd", "router"].concat(args), { superuser: "require", err: "message" });
        const timer = setTimeout(() => {
            try { p.close("timeout"); } catch (e) { /* already closed */ }
            reject(new Error(`no reply from cygnusd router ${args[0]}`));
        }, timeoutMs || (args[0] === "apply" || args[0] === "restore" ? 120000 : 20000));
        if (input !== undefined) p.input(input);
        p.then(out => {
            clearTimeout(timer);
            try { resolve(JSON.parse(out)); } catch (e) { reject(new Error("bad reply: " + e.message)); }
        }, e => { clearTimeout(timer); reject(new Error((e && e.message) || String(e))); });
    });
}

function pill(state, text) {
    const cls = { up: "up", healthy: "up", active: "active", degraded: "degraded", activating: "activating",
                  down: "down", failed: "failed", inactive: "inactive" }[state] || "neutral";
    return `<span class="pill ${cls}">${h(text || state)}</span>`;
}

function mbps(bytes, dt) { return dt > 0 ? (bytes * 8 / dt / 1e6).toFixed(1) : "–"; }

// --------------------------------------------- data binding for forms
function getPath(obj, path) { return path.split(".").reduce((o, k) => (o == null ? o : o[k]), obj); }
function setPath(obj, path, v) {
    const ks = path.split(".");
    const last = ks.pop();
    const tgt = ks.reduce((o, k) => (o[k] == null ? (o[k] = {}) : o[k]), obj);
    tgt[last] = v;
}
function coerce(el) {
    const t = el.dataset.type || "str";
    if (t === "bool") return el.checked;
    const v = el.value.trim();
    if (t === "int") return v === "" ? 0 : parseInt(v, 10);
    if (t === "mbps") return Math.round(parseFloat(v || "0") * 1000); // UI in Mbit/s, config in kbit/s
    if (t === "optint") return v === "" ? null : parseInt(v, 10);
    if (t === "optstr") return v === "" ? null : v;
    if (t === "list") return v.split(/[\s,]+/).filter(Boolean);
    return v;
}
function shown(el) {
    const t = el.dataset.type || "str";
    const v = getPath(S.cfg, el.dataset.bind);
    if (t === "bool") { el.checked = !!v; return; }
    if (t === "mbps") { el.value = v ? v / 1000 : ""; return; }
    if (t === "list") { el.value = (v || []).join(", "); return; }
    el.value = v ?? "";
}
function bind(root) {
    $$("[data-bind]", root).forEach(el => {
        shown(el);
        el.addEventListener(el.type === "checkbox" || el.tagName === "SELECT" ? "change" : "input", () => {
            setPath(S.cfg, el.dataset.bind, coerce(el));
            dirty();
            if (el.dataset.rerender) renderTab(S.tab);
        });
    });
}
function field(label, path, type, extra) {
    return `<div><label>${h(label)}</label><input data-bind="${h(path)}" data-type="${type || "str"}" ${extra || ""}></div>`;
}
function select(label, path, options, type, rerender) {
    const opts = options.map(o => `<option value="${h(o[0])}">${h(o[1])}</option>`).join("");
    return `<div><label>${h(label)}</label><select data-bind="${h(path)}" data-type="${type || "str"}" ${rerender ? 'data-rerender="1"' : ""}>${opts}</select></div>`;
}
function check(label, path) {
    return `<div><label><input type="checkbox" data-bind="${h(path)}" data-type="bool"> ${h(label)}</label></div>`;
}

function dirty() {
    const d = JSON.stringify(S.cfg) !== JSON.stringify(S.saved);
    $("#applybar").hidden = !d;
}

// --------------------------------------------------------- overview
function renderOverview() {
    const st = S.status;
    const el = $("#tab-overview");
    if (!st || !S.cfg) { el.innerHTML = '<p class="muted">Loading…</p>'; return; }
    const now = Date.now() / 1000;
    const dt = S.prev ? now - S.prevT : 0;
    let out = "";
    if (!S.cfg.tunnels.length) out += '<div class="card">No tunnels configured yet. Add one on the <b>Tunnels</b> tab.</div>';
    for (const t of S.cfg.tunnels) {
        const ts = (st.tunnels || {})[t.name] || {};
        const s = ts.status;
        const prev = S.prev && S.prev.tunnels && S.prev.tunnels[t.name] && S.prev.tunnels[t.name].status;
        const usable = s && s.tunnel_usable;
        const nets = [S.cfg.lan.tunnel === t.name ? "LAN" : null]
            .concat(S.cfg.vlans.filter(v => v.tunnel === t.name).map(v => `VLAN ${v.id} ${v.name}`)).filter(Boolean);
        out += `<div class="card"><div class="cardhead"><h3>Tunnel ${h(t.name)} <span class="muted">· ${h(t.mode)} · ${h(t.aggregator)}</span></h3>
            ${pill(ts.service || "inactive", "service " + (ts.service || "inactive"))}
            ${s ? (usable ? pill("up", "tunnel up") : pill("down", "tunnel down: WAN load balancing")) : ""}
            <button data-svc="restart" data-t="${h(t.name)}">Restart</button>
            <button data-svc="${ts.service === "active" ? "stop" : "start"}" data-t="${h(t.name)}">${ts.service === "active" ? "Stop" : "Start"}</button></div>
            <div class="muted">Carries: ${h(nets.join(", ") || "nothing yet (assign a LAN/VLAN on WAN & LAN)")}${s && s.session ? ` · session age ${h(s.session.age_s)} s` : ""}${!ts.has_key ? ' · <span class="err">no key generated</span>' : ""}</div>`;
        if (s) {
            out += `<table><tr><th>Link</th><th>Interface</th><th>State</th><th>RTT ms</th><th>Jitter ms</th><th>Loss %</th><th>Tx Mbit/s</th><th>Rx Mbit/s</th><th>State changes</th></tr>`;
            for (const l of s.links) {
                const pl = prev && prev.links.find(x => x.id === l.id);
                out += `<tr><td>${h(l.name)}</td><td>${h(l.interface)}</td><td>${pill(l.state)}</td>
                  <td class="num">${l.srtt_ms.toFixed(1)}</td><td class="num">${l.rttvar_ms.toFixed(1)}</td><td class="num">${l.loss_pct.toFixed(1)}</td>
                  <td class="num">${pl ? mbps(l.tx_bytes - pl.tx_bytes, dt) : "–"}</td><td class="num">${pl ? mbps(l.rx_bytes - pl.rx_bytes, dt) : "–"}</td>
                  <td class="num">${h(l.transitions)}</td></tr>`;
            }
            out += `</table><div class="muted">Through tunnel: ${prev ? mbps(s.tun.rx_bytes - prev.tun.rx_bytes, dt) : "–"} Mbit/s up, ${prev ? mbps(s.tun.tx_bytes - prev.tun.tx_bytes, dt) : "–"} Mbit/s down ·
              duplicates dropped ${h(s.drops.replay_or_dup)} · queue drops ${h(s.drops.queue)} · FEC recovered ${h(s.fec_stats.recovered)} · handshakes ${h(s.handshakes)}</div>`;
        }
        out += "</div>";
    }
    const nd = st.netd;
    out += '<div class="card"><h3>WAN links (direct internet / fallback load balancing)</h3>';
    if (nd && nd.wans) {
        out += "<table><tr><th>WAN</th><th>Interface</th><th>Health</th><th>Ping ms</th><th>Share of fallback traffic</th><th>Route</th></tr>";
        for (const w of nd.wans) {
            out += `<tr><td>${h(w.name)}${w.standby ? ' <span class="muted">(standby)</span>' : ""}</td><td>${h(w.interface)}</td>
              <td>${pill(w.healthy ? "healthy" : "down", w.healthy ? "healthy" : "down")}</td><td class="num">${w.rtt_ms != null ? w.rtt_ms.toFixed(1) : "–"}</td>
              <td class="num">${h(w.lb_share_pct)} %</td><td>${w.has_route ? "yes" : '<span class="err">no route (no DHCP lease?)</span>'}</td></tr>`;
        }
        out += "</table>";
    } else {
        out += '<p class="muted">Network helper not running (apply a configuration first).</p>';
    }
    out += "</div>";
    out += `<div class="card"><h3>Recent alerts</h3>${(st.alerts || []).length ? "<pre>" + h(st.alerts.join("\n")) + "</pre>" : '<p class="muted">None.</p>'}</div>`;
    out += `<p class="muted">cygnusd ${h(st.version)}</p>`;
    el.innerHTML = out;
    $$("[data-svc]", el).forEach(b => b.addEventListener("click", () => {
        b.disabled = true;
        run(["service", b.dataset.svc, b.dataset.t]).then(() => toast(`${b.dataset.svc}: ${b.dataset.t}`))
            .catch(e => toast(e.message, true)).finally(poll);
    }));
}

function renderBanner() {
    const st = S.status;
    let out = "";
    if (st && st.pending_confirm_s != null) {
        out += `<div class="msg info"><b>Confirm the new configuration.</b> It will be rolled back automatically in ${h(st.pending_confirm_s)} s if not confirmed.
          <button id="btn-confirm" class="primary">Keep this configuration</button> <button id="btn-rollback">Roll back now</button></div>`;
    }
    if (st && st.compat && st.compat.ok === false) {
        out += `<div class="msg bad"><b>Compatibility problem after a system update:</b> ${h(st.compat.problems.join("; "))}</div>`;
    }
    $("#banner").innerHTML = out;
    const c = $("#btn-confirm");
    if (c) c.addEventListener("click", () => run(["confirm"]).then(() => { toast("Configuration kept."); poll(); }).catch(e => toast(e.message, true)));
    const r = $("#btn-rollback");
    if (r) r.addEventListener("click", () => run(["rollback"]).then(() => { toast("Rolled back."); load(); }).catch(e => toast(e.message, true)));
}

// ----------------------------------------------------------- tunnels
const MODES = [["duplicate", "Duplicate: every packet on every link (zero-gap failover)"],
               ["bond_failover", "Bond + failover: aggregate bandwidth, fast failover"],
               ["bond_fec", "Bond + FEC: aggregate with parity across links"]];

function renderTunnels() {
    const el = $("#tab-tunnels");
    let out = '<p class="muted">Each tunnel connects to one instance on the aggregator. Assign networks to tunnels on the <b>WAN &amp; LAN</b> tab.</p>';
    S.cfg.tunnels.forEach((t, i) => {
        const p = `tunnels.${i}`;
        out += `<div class="card"><div class="cardhead"><h3>${h(t.name || "(new tunnel)")}</h3>
            <button data-genkey="${i}">Router key</button><button data-snippet="${i}">Aggregator config</button>
            <button class="danger" data-del="${i}">Delete</button></div><div class="grid">
            ${field("Name", p + ".name")}
            ${select("Mode", p + ".mode", MODES, "str", true)}
            ${field("Aggregator (host:port)", p + ".aggregator")}
            ${field("Aggregator public key", p + ".server_public_key")}
            ${field("Tunnel address (router side, /30)", p + ".address")}
            ${field("MTU", p + ".mtu", "int")}
            ${t.mode === "bond_fec" ? field("FEC data shares k", p + ".fec_k", "int") + field("FEC parity shares m", p + ".fec_m", "int") : ""}
            ${check("Enabled", p + ".enabled")}
            </div><label>WANs used (none ticked = all)</label><div class="row">
            ${S.cfg.wans.map(w => `<label><input type="checkbox" data-tw="${i}" value="${h(w.name)}" ${t.wans.includes(w.name) ? "checked" : ""}> ${h(w.name)}</label>`).join(" ")}
            </div><div id="tunnel-extra-${i}"></div></div>`;
    });
    out += '<button id="btn-add-tunnel">Add tunnel</button>';
    el.innerHTML = out;
    bind(el);
    $$("[data-tw]", el).forEach(cb => cb.addEventListener("change", () => {
        const t = S.cfg.tunnels[cb.dataset.tw];
        t.wans = $$(`[data-tw="${cb.dataset.tw}"]`, el).filter(x => x.checked).map(x => x.value);
        dirty();
    }));
    $$("[data-del]", el).forEach(b => b.addEventListener("click", () => {
        const t = S.cfg.tunnels[b.dataset.del];
        if (!confirm(`Delete tunnel ${t.name}? Networks using it will fall back to plain WAN load balancing.`)) return;
        S.cfg.tunnels.splice(b.dataset.del, 1);
        if (S.cfg.lan.tunnel === t.name) S.cfg.lan.tunnel = null;
        S.cfg.vlans.forEach(v => { if (v.tunnel === t.name) v.tunnel = null; });
        dirty(); renderTunnels();
    }));
    $$("[data-genkey]", el).forEach(b => b.addEventListener("click", () => {
        const t = S.cfg.tunnels[b.dataset.genkey];
        run(["genkey", t.name]).then(r => {
            $(`#tunnel-extra-${b.dataset.genkey}`).innerHTML = `<label>Router public key for ${h(t.name)} (the aggregator needs this; created once, kept across changes)</label><pre>${h(r.public_key)}</pre>`;
        }).catch(e => toast(e.message, true));
    }));
    $$("[data-snippet]", el).forEach(b => b.addEventListener("click", () => {
        const t = S.cfg.tunnels[b.dataset.snippet];
        if (JSON.stringify(S.cfg) !== JSON.stringify(S.saved)) { toast("Apply your changes first, then fetch the aggregator config.", true); return; }
        run(["agg-snippet", t.name]).then(r => {
            $(`#tunnel-extra-${b.dataset.snippet}`).innerHTML = `<label>Install on the aggregator (see the comments)</label><pre>${h(r.snippet)}</pre>`;
        }).catch(e => toast(e.message, true));
    }));
    $("#btn-add-tunnel").addEventListener("click", () => {
        const n = S.cfg.tunnels.length;
        S.cfg.tunnels.push({ name: `tunnel${n + 1}`, mode: "duplicate", aggregator: "", server_public_key: "",
                             address: `10.99.${n}.2/30`, mtu: 1380, wans: [], fec_k: 2, fec_m: 1, enabled: true });
        dirty(); renderTunnels();
    });
}

// ---------------------------------------------------------- networks
function ifaceOptions() {
    const ifs = ((S.status && S.status.interfaces) || []).map(i => [i.name, `${i.name}${i.carrier ? " (link up" + (i.speed_mbps > 0 ? ", " + i.speed_mbps + " Mb/s" : "") + ")" : " (no link)"}`]);
    const used = [S.cfg.lan.interface].concat(S.cfg.wans.map(w => w.interface));
    for (const u of used) if (u && !ifs.find(x => x[0] === u)) ifs.push([u, u + " (not present)"]);
    return ifs;
}
function tunnelOptions() {
    return [["", "No tunnel: plain WAN load balancing"]].concat(S.cfg.tunnels.map(t => [t.name, `Tunnel ${t.name} (${t.mode})`]));
}

function renderNetworks() {
    const el = $("#tab-networks");
    const ifs = ifaceOptions();
    let out = "<h2>WAN links</h2>";
    S.cfg.wans.forEach((w, i) => {
        const p = `wans.${i}`;
        out += `<div class="card"><div class="cardhead"><h3>${h(w.name)}</h3><button class="danger" data-delwan="${i}">Remove</button></div><div class="grid">
          ${field("Name", p + ".name")}
          ${select("Interface", p + ".interface", ifs)}
          ${select("Addressing", p + ".addressing", [["dhcp", "DHCP"], ["static", "Static"]], "str", true)}
          ${w.addressing === "static" ? field("Address (a.b.c.d/len)", p + ".address", "optstr") + field("Gateway", p + ".gateway", "optstr") : ""}
          ${field("Download Mbit/s", p + ".down_kbps", "mbps")}
          ${field("Upload Mbit/s", p + ".up_kbps", "mbps")}
          ${select("Role", p + ".role", [["active", "Active"], ["standby", "Standby (only if no active WAN works)"]])}
          ${field("Tunnel probe interval ms (blank = 20)", p + ".probe_interval_ms", "optint")}
          ${field("Health-check targets", p + ".monitor_targets", "list")}
          ${check("Enabled", p + ".enabled")}</div></div>`;
    });
    out += '<button id="btn-add-wan">Add WAN</button>';
    out += `<h2>LAN (untagged)</h2><div class="card"><div class="grid">
        ${select("Interface", "lan.interface", ifs)}
        ${field("Router address (a.b.c.d/len)", "lan.address")}
        ${select("Internet via", "lan.tunnel", tunnelOptions(), "optstr")}
        ${check("DHCP server", "lan.dhcp.enabled")}
        ${field("DHCP pool offset", "lan.dhcp.pool_offset", "int")}
        ${field("DHCP pool size", "lan.dhcp.pool_size", "int")}
        ${check("Allow management (this page, SSH)", "lan.management")}</div></div>`;
    out += "<h2>VLANs (tagged on the LAN port)</h2>";
    S.cfg.vlans.forEach((v, i) => {
        const p = `vlans.${i}`;
        out += `<div class="card"><div class="cardhead"><h3>VLAN ${h(v.id)} ${h(v.name)}</h3><button class="danger" data-delvlan="${i}">Remove</button></div><div class="grid">
          ${field("Name", p + ".name")}
          ${field("VLAN id", p + ".id", "int")}
          ${field("Router address (a.b.c.d/len)", p + ".address")}
          ${select("Internet via", p + ".tunnel", tunnelOptions(), "optstr")}
          ${check("DHCP server", p + ".dhcp.enabled")}
          ${field("DHCP pool offset", p + ".dhcp.pool_offset", "int")}
          ${field("DHCP pool size", p + ".dhcp.pool_size", "int")}
          ${check("Allow management", p + ".management")}</div></div>`;
    });
    out += '<button id="btn-add-vlan">Add VLAN</button>';
    out += `<h2>DNS</h2><div class="card"><div class="grid">${field("Upstream DNS servers (given to clients)", "dns", "list")}</div></div>`;
    el.innerHTML = out;
    bind(el);
    $$("[data-delwan]", el).forEach(b => b.addEventListener("click", () => { S.cfg.wans.splice(b.dataset.delwan, 1); dirty(); renderNetworks(); }));
    $$("[data-delvlan]", el).forEach(b => b.addEventListener("click", () => { S.cfg.vlans.splice(b.dataset.delvlan, 1); dirty(); renderNetworks(); }));
    $("#btn-add-wan").addEventListener("click", () => {
        S.cfg.wans.push({ name: `wan${S.cfg.wans.length + 1}`, interface: "", addressing: "dhcp", address: null, gateway: null,
                          down_kbps: 0, up_kbps: 0, role: "active", probe_interval_ms: null, monitor_targets: ["1.1.1.1", "9.9.9.9"], enabled: true });
        dirty(); renderNetworks();
    });
    $("#btn-add-vlan").addEventListener("click", () => {
        const id = 10 * (S.cfg.vlans.length + 2);
        S.cfg.vlans.push({ name: `vlan${id}`, id, address: `10.10.${id}.1/24`, dhcp: { enabled: true, pool_offset: 100, pool_size: 100 }, tunnel: null, management: false });
        dirty(); renderNetworks();
    });
}

// ---------------------------------------------------------- settings
function renderSettings() {
    const el = $("#tab-settings");
    const e = S.cfg.alerts.email;
    let out = "<h2>Email alerts</h2><div class=\"card\">";
    if (!e) {
        out += '<p class="muted">Alerts currently go to the system journal and the list on the Overview tab only.</p><button id="btn-email-on">Set up email alerts</button>';
    } else {
        out += `<div class="grid">
          ${check("Send alert emails", "alerts.email.enabled")}
          ${field("To", "alerts.email.to")}
          ${field("From", "alerts.email.from")}
          ${field("SMTP server", "alerts.email.smtp_host")}
          ${field("SMTP port", "alerts.email.smtp_port", "int")}
          ${select("Encryption", "alerts.email.tls", [["starttls", "STARTTLS (port 587)"], ["tls", "TLS (port 465)"], ["none", "None"]])}
          ${field("SMTP username (blank = no login)", "alerts.email.username", "optstr")}
          <div><label>SMTP password ${S.status && S.status.smtp_password_set ? "(set)" : "(not set)"}</label><input id="smtp-pw" type="password" autocomplete="new-password"></div>
          </div><div class="row"><button id="btn-pw">Save password</button><button id="btn-test">Send test email</button>
          <span class="muted">Apply changes before testing.</span></div>`;
    }
    out += "</div>";
    out += `<h2>Automatic updates</h2><div class="card"><p class="muted">Debian security updates install automatically every day. Kernel updates need a reboot.</p><div class="grid">
        ${check("Reboot automatically when an update needs it", "updates.auto_reboot")}
        ${field("Reboot time (HH:MM)", "updates.reboot_time")}
        ${field("Router hostname", "hostname")}</div></div>`;
    out += `<h2>Backup &amp; restore</h2><div class="card"><p class="muted">The backup contains the router configuration and the tunnel keys. Keep it somewhere safe.</p>
        <div class="row"><button id="btn-backup">Download backup</button>
        <label style="margin:0">Restore: <input id="restore-file" type="file" accept=".gz,.tgz" style="width:auto"></label></div></div>`;
    el.innerHTML = out;
    bind(el);
    const on = $("#btn-email-on");
    if (on) on.addEventListener("click", () => {
        S.cfg.alerts.email = { enabled: true, to: "", from: "", smtp_host: "", smtp_port: 587, tls: "starttls", username: null };
        dirty(); renderSettings();
    });
    const pw = $("#btn-pw");
    if (pw) pw.addEventListener("click", () => run(["set-smtp-password"], $("#smtp-pw").value)
        .then(() => { toast("SMTP password saved."); $("#smtp-pw").value = ""; poll(); }).catch(err => toast(err.message, true)));
    const te = $("#btn-test");
    if (te) te.addEventListener("click", () => {
        te.disabled = true;
        run(["test-alert"]).then(r => toast(r.ok ? "Test email sent." : "Test email failed:\n" + r.output, !r.ok))
            .catch(err => toast(err.message, true)).finally(() => { te.disabled = false; });
    });
    $("#btn-backup").addEventListener("click", () => {
        const f = `/var/lib/cygnus/backup-${Date.now()}.tar.gz`;
        run(["backup", f])
            .then(() => cockpit.file(f, { binary: true, superuser: "require" }).read())
            .then(data => {
                const a = document.createElement("a");
                a.href = URL.createObjectURL(new Blob([data], { type: "application/gzip" }));
                a.download = `cygnus-backup-${new Date().toISOString().slice(0, 10)}.tar.gz`;
                a.click();
                cockpit.spawn(["rm", "-f", f], { superuser: "require" });
            }).catch(err => toast(err.message, true));
    });
    $("#restore-file").addEventListener("change", ev => {
        const file = ev.target.files[0];
        if (!file || !confirm("Restore this backup? The current configuration and keys are replaced (you'll have 120 s to confirm).")) return;
        file.arrayBuffer().then(buf => {
            const f = "/var/lib/cygnus/restore.tar.gz";
            return cockpit.file(f, { binary: true, superuser: "require" }).replace(new Uint8Array(buf))
                .then(() => run(["restore", f]));
        }).then(r => { toast(r.log.join("\n")); load(); }).catch(err => toast(err.message, true));
    });
}

// ------------------------------------------------------------- apply
function applyChanges() {
    const btn = $("#btn-apply");
    btn.disabled = true;
    const json = JSON.stringify(S.cfg);
    run(["validate", "-"], json)
        .then(() => run(["apply", "-", "--confirm", "120"], json))
        .then(r => { toast(r.log.join("\n")); return load(); })
        .catch(e => toast("Not applied:\n" + e.message, true))
        .finally(() => { btn.disabled = false; });
}

// ------------------------------------------------------------- main
function renderTab(t) {
    S.tab = t;
    $$("#tabs button").forEach(b => b.classList.toggle("active", b.dataset.tab === t));
    $$(".tab").forEach(s => s.classList.toggle("active", s.id === "tab-" + t));
    if (!S.cfg) return;
    if (t === "overview") renderOverview();
    if (t === "tunnels") renderTunnels();
    if (t === "networks") renderNetworks();
    if (t === "settings") renderSettings();
}

let polling = false;
function poll() {
    if (polling) return Promise.resolve(); // never pile up behind a slow call
    polling = true;
    return run(["status"], undefined, 8000).then(st => {
        S.prev = S.status; S.prevT = S.statusT || 0;
        S.status = st; S.statusT = Date.now() / 1000;
        renderBanner();
        if (S.tab === "overview") renderOverview();
    }).catch(e => { $("#banner").innerHTML = `<div class="msg bad">Cannot read router status: ${h(e.message)}</div>`; })
      .finally(() => { polling = false; });
}

function load(attempt) {
    if (!S.cfg) $("#tab-" + S.tab).innerHTML = '<p class="muted">Loading…</p>';
    return run(["show"], undefined, 8000).then(c => {
        S.cfg = c; S.saved = clone(c);
        dirty();
        renderTab(S.tab);
    }).catch(e => {
        $("#banner").innerHTML = `<div class="msg bad">Cannot load configuration: ${h(e.message)} (retrying)</div>`;
        // keep trying: right after admin access is switched on, the first
        // calls can be lost while Cockpit re-establishes the privileged bridge
        return new Promise(r => setTimeout(r, 2000)).then(() => load((attempt || 0) + 1));
    });
}

let probeTimer = null;
// Cockpit's permission object can stay "unknown" (null) without ever firing
// "changed" (e.g. in a frame reloaded after access was switched on), so
// until the page has started, also probe with a no-op superuser command.
function probe() {
    if (started || probeTimer) return;
    const once = () => {
        new Promise((res, rej) => cockpit.spawn(["true"], { superuser: "require", err: "ignore" }).then(res, rej))
            .then(() => { clearInterval(probeTimer); probeTimer = null; start(); })
            .catch(() => {});
    };
    probeTimer = setInterval(once, 2000);
    once();
}

function limited() {
    if (started) return;
    $("#banner").innerHTML = '<div class="msg info"><b>Administrative access is needed.</b> ' +
        'Click <b>Limited access</b> at the top of the window and enter your password; this page then loads automatically.</div>';
    $$(".tab").forEach(t => { t.innerHTML = ""; });
}

let started = false;
function start() {
    if (started) return;
    started = true;
    try { sessionStorage.removeItem("cygnus-reloads"); } catch (e) { /* no storage */ }
    $("#banner").innerHTML = "";
    load().then(poll);
    setInterval(poll, 2000);
}

document.addEventListener("DOMContentLoaded", () => {
    $$("#tabs button").forEach(b => b.addEventListener("click", () => renderTab(b.dataset.tab)));
    $("#btn-apply").addEventListener("click", applyChanges);
    $("#btn-discard").addEventListener("click", () => { S.cfg = clone(S.saved); dirty(); renderTab(S.tab); });
    window.addEventListener("unhandledrejection", ev => {
        ev.preventDefault();
        toast(String((ev.reason && ev.reason.message) || ev.reason), true);
    });
    // everything on this page needs root (Cockpit's superuser channel)
    const perm = cockpit.permission({ admin: true });
    const check = () => {
        if (perm.allowed) start();
        else if (perm.allowed === false) limited();
    };
    perm.addEventListener("changed", check);
    check();
    probe();
    // Watchdog: if this frame was loaded while Cockpit was switching
    // privilege, its bridge connection can break during setup ("received
    // message before init") and every call hangs. Reload the frame (at most
    // 3 times per tab session) unless we started or are showing the
    // "limited access" message.
    setTimeout(() => {
        if (started || $("#banner").innerText.trim()) return;
        let n = 0;
        try { n = Number(sessionStorage.getItem("cygnus-reloads")) || 0; } catch (e) { /* no storage */ }
        if (n < 3) {
            try { sessionStorage.setItem("cygnus-reloads", String(n + 1)); } catch (e) { /* no storage */ }
            window.location.reload();
        } else {
            $("#banner").innerHTML = '<div class="msg bad">Cannot reach the router backend. Reload the page; if it persists, check <b>Services → cockpit</b>.</div>';
        }
    }, 10000);
});
