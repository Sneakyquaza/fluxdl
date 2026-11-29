// Page d'options : port, jeton, accès à l'appli, cookies.
"use strict";

const $ = (id) => document.getElementById(id);
const COOKIE_PERMS = { permissions: ["cookies"], origins: ["<all_urls>"] };

function showMsg(id, text, ok) {
  const el = $(id);
  el.textContent = text;
  el.className = "msg " + (ok ? "ok" : "err");
}

function readPort() {
  const n = Number($("port").value);
  return Number.isInteger(n) && n >= 1024 && n <= 65535 ? n : null;
}

async function saveConnection() {
  const port = readPort();
  if (port === null) return false;
  await saveSettings({ port, token: $("token").value.trim() });
  return true;
}

async function refreshAccess() {
  $("accessCard").hidden = await hasAppAccess();
}

function setTest(cls, text) {
  $("orb").className = "orb " + cls;
  $("testMsg").textContent = text;
}

async function testConnection() {
  if (!(await saveConnection())) {
    setTest("off", t("optPortInvalid"));
    return;
  }
  $("test").disabled = true;
  setTest("", t("optTesting"));
  const res = await ping();
  $("test").disabled = false;
  $("updateCard").hidden = !(await needsManualReload(res));
  const texts = {
    unpaired: "statusNotPaired",
    noaccess: "statusNoAccess",
    down: "statusNotRunning",
    origin: "statusBadOrigin",
  };
  if (res.state === "ok") {
    setTest("on", t("statusConnected", [String(res.data?.version ?? "?")]));
  } else {
    setTest("off", t(texts[res.state] ?? "statusError"));
  }
}

async function init() {
  localizePage();
  const s = await getSettings();
  $("port").value = s.port;
  $("token").value = s.token;

  // Les cookies ne restent actifs que si la permission est encore là
  let cookiesOk = false;
  try {
    cookiesOk = await api.permissions.contains(COOKIE_PERMS);
  } catch {
    // API indisponible
  }
  $("sendCookies").checked = s.sendCookies && cookiesOk;

  $("port").addEventListener("change", () => {
    if (readPort() === null) setTest("off", t("optPortInvalid"));
    else saveConnection();
  });
  $("token").addEventListener("change", saveConnection);

  $("toggleToken").addEventListener("click", () => {
    const hidden = $("token").type === "password";
    $("token").type = hidden ? "text" : "password";
    $("toggleToken").textContent = t(hidden ? "optHide" : "optShow");
  });

  $("test").addEventListener("click", testConnection);
  $("openGuide").addEventListener("click", () => api.tabs.create({ url: GUIDE_URL }));

  // Orbes grises jamais muettes : « pas encore connecté », ou l'état réel si un jeton est là
  $("pairMsg").textContent = t("statusNotYet");
  setTest("", t("statusNotYet"));
  if (s.token) {
    testConnection().then(() => {
      if (!$("orb").classList.contains("on")) return;
      $("pairOrb").className = "orb on";
      $("pairMsg").textContent = t("pairPaired");
    });
  }

  // Appairage automatique ; Firefox : l'accès à 127.0.0.1 se demande dans le même clic
  const pair = async () => {
    $("pair").disabled = true;
    $("pairOrb").className = "orb";
    $("pairMsg").textContent = t("pairWaiting");
    const res = await api.runtime.sendMessage({ type: "fluxdl-pair" });
    $("pair").disabled = false;
    $("pairOrb").className = "orb " + (res?.state === "paired" ? "on" : "off");
    $("pairMsg").textContent = pairText(res?.state);
  };
  $("pair").addEventListener("click", () => {
    if ($("accessCard").hidden) {
      pair();
      return;
    }
    api.permissions.request({ origins: [APP_ORIGIN] }).then(
      (granted) => {
        if (!granted) {
          $("pairMsg").textContent = t("optPermDenied");
          return;
        }
        refreshAccess();
        pair();
      },
      () => ($("pairMsg").textContent = t("optPermDenied"))
    );
  });
  // Jeton reçu (ici ou par l'arrière-plan après l'installation) : champ à jour
  api.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && changes.token) $("token").value = changes.token.newValue ?? "";
  });

  // permissions.request doit être appelé directement dans le geste utilisateur
  $("grant").addEventListener("click", () => {
    api.permissions.request({ origins: [APP_ORIGIN] }).then(
      (granted) => {
        showMsg("accessMsg", t(granted ? "optAccessGranted" : "optPermDenied"), granted);
        if (granted) refreshAccess();
      },
      () => showMsg("accessMsg", t("optPermDenied"), false)
    );
  });

  $("sendCookies").addEventListener("change", async (e) => {
    if (!e.target.checked) {
      await saveSettings({ sendCookies: false });
      dropCookiePermission();
      $("cookieMsg").textContent = "";
      return;
    }
    api.permissions.request(COOKIE_PERMS).then(
      (granted) => {
        e.target.checked = granted;
        saveSettings({ sendCookies: granted });
        showMsg("cookieMsg", granted ? t("saved") : t("optPermDenied"), granted);
      },
      () => {
        e.target.checked = false;
        saveSettings({ sendCookies: false });
        showMsg("cookieMsg", t("optPermDenied"), false);
      }
    );
  });

  // Capture, bouton flottant, listes de sites
  for (const id of ["autoCapture", "captureAll", "floatButton"]) {
    $(id).checked = !!s[id];
    $(id).addEventListener("change", async (e) => {
      await saveSettings({ [id]: e.target.checked });
      if (id !== "floatButton") showMsg("captureMsg", t("saved"), true);
    });
  }
  for (const id of ["allowSites", "denySites", "cookieSites"]) {
    $(id).value = parseList(s[id]).join("\n");
    $(id).addEventListener("change", async (e) => {
      const clean = parseList(e.target.value).join("\n");
      e.target.value = clean;
      await saveSettings({ [id]: clean });
      showMsg(id === "cookieSites" ? "cookieMsg" : "captureMsg", t("saved"), true);
    });
  }

  videoSites(s);
  refreshAccess();
}

// Permission « cookies » rendue quand plus rien ne s'en sert (fichiers ni sites vidéo)
async function dropCookiePermission() {
  const s = await getSettings();
  if (s.sendCookies || Object.values(s.videoCookies || {}).some(Boolean)) return;
  api.permissions.remove({ permissions: ["cookies"] }).catch(() => {});
}

// Un interrupteur « cookies de connexion » par site vidéo (désactivé par défaut)
async function videoSites(s) {
  for (const site of VIDEO_SITES) {
    const perms = { permissions: ["cookies"], origins: siteOrigins(site, site.cookieDomains) };
    let granted = false;
    try {
      granted = await api.permissions.contains(perms);
    } catch {
      // API indisponible
    }
    const box = document.createElement("div");
    box.className = "site";
    const h = document.createElement("h3");
    h.textContent = site.name;
    const label = document.createElement("label");
    label.className = "switch";
    const text = document.createElement("span");
    text.textContent = t("optVideoCookies");
    const input = document.createElement("input");
    input.type = "checkbox";
    input.id = "videoCookies-" + site.id;
    input.checked = !!s.videoCookies?.[site.id] && granted;
    const track = document.createElement("span");
    track.className = "track";
    label.append(text, input, track);
    box.append(h, label);
    $("videoSites").append(box);
    const save = async (on) => {
      const cur = (await getSettings()).videoCookies || {};
      await saveSettings({ videoCookies: { ...cur, [site.id]: on } });
      input.checked = on;
    };
    input.addEventListener("change", (e) => {
      if (!e.target.checked) {
        save(false).then(dropCookiePermission);
        showMsg("videoMsg", t("saved"), true);
        return;
      }
      // Demandée dans le clic : accès aux cookies de CE site seulement
      api.permissions.request(perms).then(
        (ok) => {
          save(ok);
          showMsg("videoMsg", ok ? t("saved") : t("optPermDenied"), ok);
        },
        () => {
          save(false);
          showMsg("videoMsg", t("optPermDenied"), false);
        }
      );
    });
  }
}

init();
