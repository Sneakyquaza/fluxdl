// Arrière-plan : menus contextuels, capture auto, bouton flottant, page de liens, repli navigateur.
// Permissions : voir README.md (le script de contenu sur http(s) est la seule nouveauté de la 0.2.1 :
// bouton flottant + liste des liens ; pas de tabs/scripting/activeTab/webRequest).
// Seul endroit qui parle à l'appli (jeton) : le script de contenu et la page de liens passent par ici.
"use strict";

// Chrome (service worker) charge common.js ici ; Firefox le liste dans le manifeste
if (typeof importScripts === "function") importScripts("common.js", "sites.js");

const MENU_LINK = "fluxdl-download";
const MENU_MEDIA = "fluxdl-media";
const MENU_PAGE = "fluxdl-page";
const MENU_SELECTION = "fluxdl-selection";
const MENU_VIDEO = "fluxdl-video";
const MAX_URL = 8192;
const MAX_LINKS = 2000;
const FALLBACK_STATES = ["down", "unpaired", "noaccess"];

// Téléchargements lancés par l'extension elle-même (repli) : à ne pas capturer
const ownUrls = new Set();
const ownIds = new Set();

let lastNotif = 0;
function notify(message, throttle) {
  const now = Date.now();
  if (throttle && now - lastNotif < 8000) return;
  lastNotif = now;
  api.notifications.create({
    type: "basic",
    iconUrl: api.runtime.getURL("icons/icon48.png"),
    title: "fluxdl",
    message,
  });
}

// Badge « ! » sur l'icône : effacé à l'ouverture du popup
function flagBadge() {
  try {
    api.action.setBadgeBackgroundColor({ color: "#d63a2f" });
    api.action.setBadgeText({ text: "!" });
  } catch {
    // action indisponible
  }
}

async function setupMenu() {
  try {
    await api.contextMenus.removeAll();
  } catch {
    // rien à retirer
  }
  api.contextMenus.create({ id: MENU_LINK, title: t("menuDownload"), contexts: ["link"] });
  api.contextMenus.create({ id: MENU_MEDIA, title: t("menuDownloadMedia"), contexts: ["video", "audio"] });
  api.contextMenus.create({
    id: MENU_PAGE,
    title: t("menuDownloadAll"),
    contexts: ["page"],
    documentUrlPatterns: ["http://*/*", "https://*/*"],
  });
  api.contextMenus.create({
    id: MENU_SELECTION,
    title: t("menuDownloadSelection"),
    contexts: ["selection"],
    documentUrlPatterns: ["http://*/*", "https://*/*"],
  });
  // Pages des sites vidéo (YouTube, Twitch…) : le lien de la page part comme vidéo
  api.contextMenus.create({
    id: MENU_VIDEO,
    title: t("menuDownloadVideo"),
    contexts: ["page", "video"],
    documentUrlPatterns: VIDEO_SITES.flatMap((s) => siteOrigins(s)),
  });
}

api.runtime.onInstalled.addListener(setupMenu);

// Appairage : une seule tentative à la fois (popup, options, installation)
let pairing = null;
function pairOnce() {
  if (!pairing) {
    pairing = pairWithApp().finally(() => (pairing = null));
    // Appairée : l'appli est peut-être plus récente que l'extension
    pairing.then((state) => state === "paired" && checkUpdate());
  }
  return pairing;
}

// ---- Mise à jour de l'extension (0.2.17) ----
// L'appli réécrit le dossier de l'extension non empaquetée à chaque lancement d'une nouvelle
// version (avant de répondre au ping) ; runtime.reload() relit ce dossier. Vérifié au démarrage
// du service worker, après chaque envoi ou appairage, à l'ouverture du popup et des options, et
// toutes les 5 min. Une seule tentative par version (reloadTried) : si la version n'a pas changé
// (extension chargée d'un autre dossier, module temporaire Firefox relu depuis son zip), le popup
// et les options demandent de la recharger à la main (reloadDecision → notice).
const UPDATE_ALARM = "fluxdl-update";
let sending = 0; // envois en cours : pas de rechargement au milieu

async function whileSending(work) {
  sending++;
  try {
    return await work();
  } finally {
    sending--;
    checkUpdate();
  }
}

async function checkUpdate() {
  const res = await ping();
  if (res.state !== "ok") return;
  const version = res.data?.version;
  const { reloadTried } = await api.storage.local.get("reloadTried");
  // Page de liens ou options ouvertes dans un onglet : un rechargement les fermerait
  const tabs = await api.runtime.getContexts?.({ contextTypes: ["TAB"] }).catch(() => []);
  const busy = sending > 0 || !!pairing || !!tabs?.length;
  if (reloadDecision(version, api.runtime.getManifest().version, reloadTried, busy) !== "reload") return;
  await api.storage.local.set({ reloadTried: version });
  api.runtime.reload();
}

if (api.alarms) {
  api.alarms.onAlarm.addListener((alarm) => alarm.name === UPDATE_ALARM && checkUpdate());
  // Recréer l'alarme à chaque réveil la repousserait sans fin
  api.alarms.get(UPDATE_ALARM).then((a) => a || api.alarms.create(UPDATE_ALARM, { periodInMinutes: 5 }));
}
checkUpdate();

// Juste installée et pas encore appairée : une tentative, si l'appli tourne
api.runtime.onInstalled.addListener(async (details) => {
  if (details.reason !== "install" || (await getSettings()).token) return;
  if ((await pairOnce()) === "paired") notify(t("pairPaired"));
});
api.runtime.onStartup?.addListener(setupMenu);

// Vrai si l'option, la permission et la liste de sites permettent les cookies pour ce lien
async function cookiesAllowed(url, settings) {
  if (!settings.sendCookies || !api.cookies) return false;
  if (parseList(settings.cookieSites).length && !hostInList(hostOf(url), settings.cookieSites)) return false;
  try {
    return await api.permissions.contains({ permissions: ["cookies"], origins: ["<all_urls>"] });
  } catch {
    return false;
  }
}

// Cookies du site, si l'option, la permission et la liste de sites le permettent
async function cookiesFor(url, settings) {
  if (!(await cookiesAllowed(url, settings))) return undefined;
  try {
    const list = await api.cookies.getAll({ url });
    if (!list.length) return undefined;
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return undefined;
  }
}

// ---- Vidéos (pages YouTube, Twitch…) ----

// Magasin de cookies de l'onglet (fenêtre privée, conteneur Firefox) : le bon compte
async function storeIdFor(tab) {
  if (tab?.cookieStoreId) return tab.cookieStoreId;
  try {
    const stores = await api.cookies.getAllCookieStores();
    return stores.find((s) => s.tabIds.includes(tab?.id))?.id;
  } catch {
    return undefined;
  }
}

// Cookies de connexion du site, seulement si l'utilisateur l'a permis pour CE site (désactivé par
// défaut) et que la permission est là ; forme structurée (fichier Netscape écrit par l'appli).
async function videoCookies(site, tab, settings) {
  if (!settings.videoCookies?.[site.id] || !api.cookies) return undefined;
  try {
    const ok = await api.permissions.contains({ permissions: ["cookies"], origins: siteOrigins(site, site.cookieDomains) });
    if (!ok) return undefined;
    const storeId = await storeIdFor(tab);
    const out = [];
    for (const domain of site.cookieDomains) {
      for (const c of await api.cookies.getAll(storeId ? { domain, storeId } : { domain })) {
        out.push({
          name: c.name,
          value: c.value,
          domain: c.domain,
          path: c.path || "/",
          secure: !!c.secure,
          httpOnly: !!c.httpOnly,
          expiry: c.session ? 0 : Math.floor(c.expirationDate || 0),
        });
      }
    }
    return out.length ? out.slice(0, 300) : undefined;
  } catch {
    return undefined;
  }
}

// Raison courte d'un échec vidéo (bouton près du lecteur, popup)
function videoReason(res) {
  const state = res.state;
  if (state === "down") return t("floatNotRunning");
  if (state === "unpaired") return t("videoNotPaired");
  if (state === "noaccess") return t("videoNoAccess");
  // Appli trop ancienne : ne connaît pas la demande (400 « bad kind », 404)
  if (state === "bad" || res.status === 404) return t("videoUpdateApp");
  if (state === "rate") return t("videoRate");
  if (state === "kept" && res.status === 503) return t("videoBusy");
  return t("videoRefused", [String(res.status ?? state)]);
}

// Lien de la PAGE vidéo → appli (choix du format) ; pas de repli navigateur (rien à télécharger).
// Dernier essai gardé pour le popup (diagnostic).
async function sendVideo(url, site, tab) {
  const settings = await getSettings();
  const body = { url, kind: "video" };
  const jar = await videoCookies(site, tab, settings);
  if (jar) body.video_cookies = jar;
  let res = await callApp("/add", body, settings);
  // Pas de jeton (extension installée ou réinstallée) ou jeton refusé : appairage automatique
  // (« Autoriser ? » dans l'appli), puis nouvel envoi
  if (res.state === "unpaired" && (await pairOnce()) === "paired") res = await callApp("/add", body);
  if (FALLBACK_STATES.includes(res.state)) notify(t(res.state === "down" ? "notifVideoNotRunning" : "statusNotPaired"));
  else if (res.state !== "ok") notify(errorMessage(res));
  res.reason = res.state === "ok" ? "" : videoReason(res);
  await saveSettings({ lastVideo: { at: Date.now(), reason: res.reason } });
  return res;
}

async function sendToApp(url, extra, settings) {
  const body = { url };
  if (isHttp(extra.referrer)) body.referrer = extra.referrer;
  if (extra.filename) body.filename = extra.filename;
  if (extra.probe) body.probe = true;
  if (extra.title) body.title = extra.title; // ignoré par l'appli 0.2.x, gardé pour plus tard
  const cookies = await cookiesFor(url, settings);
  if (cookies) body.cookies = cookies;
  return callApp("/add", body, settings);
}

// Repli : le navigateur télécharge lui-même
async function browserDownload(url) {
  ownUrls.add(url);
  try {
    const id = await api.downloads.download({ url });
    ownIds.add(id);
  } catch {
    ownUrls.delete(url);
  }
}

function errorMessage(res) {
  if (res.state === "rate") return t("notifRateLimited");
  if (res.state === "origin") return t("statusBadOrigin");
  return t("notifRejected", [String(res.status ?? "?")]);
}

// Envoi manuel (menu, bouton flottant) : repli navigateur si l'appli est absente
async function sendManual(url, extra) {
  const settings = await getSettings();
  const res = await sendToApp(url, extra, settings);
  if (res.state === "ok") return "ok";
  if (res.state === "kept" && res.data?.status === "already_done") {
    notify(t("notifAlreadyDone"));
    return "kept";
  }
  if (FALLBACK_STATES.includes(res.state) || res.state === "kept") {
    await browserDownload(url);
    notify(t(res.state === "kept" ? "notifAppKept" : "notifNotRunning"));
    return "browser";
  }
  notify(errorMessage(res));
  return res.state;
}

// ---- Sonde des liens (bouton flottant) ----
// Un lien qui « ressemble » à un fichier peut donner une page web (hébergeur, page d'accueil,
// connexion, anti-robot) : le bouton n'apparaît qu'après une réponse qui est bien un fichier.
// HEAD, sinon GET Range 0-0 coupé dès les en-têtes (corps jamais lu) ; doute → pas de bouton.
const PROBE_TIMEOUT_MS = 2500;
const PROBE_TTL_MS = 10 * 60 * 1000;
const PROBE_MAX = 500;
const PROBE_PARALLEL = 4;
const probeCache = new Map(); // url → { ok, at } (ordre d'insertion = le plus ancien d'abord)
const probing = new Map(); // url → Promise<bool> (sondes en cours, partagées)
const probeQueue = [];
let probeActive = 0;

function isFileResponse(res) {
  if (!res.ok) return false; // 403/503 d'anti-robot, 404…
  if (/^\s*attachment/i.test(res.headers.get("content-disposition") || "")) return true;
  const type = (res.headers.get("content-type") || "").split(";")[0].trim().toLowerCase();
  if (type === "text/html" || type === "application/xhtml+xml") return false;
  if (res.status === 206 && res.headers.get("content-range")) return true;
  return !!type;
}

async function probeFetch(url) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), PROBE_TIMEOUT_MS);
  const opts = {
    signal: ctrl.signal,
    cache: "no-store",
    redirect: "follow",
    credentials: (await cookiesAllowed(url, await getSettings())) ? "include" : "omit",
  };
  try {
    let res = null;
    try {
      res = await fetch(url, { ...opts, method: "HEAD" });
    } catch {
      if (ctrl.signal.aborted) return false;
    }
    // HEAD refusé (405, 403 d'une adresse signée pour GET…) ou en échec : GET d'un seul octet
    if (!res?.ok) res = await fetch(url, { ...opts, headers: { Range: "bytes=0-0" } });
    return isFileResponse(res);
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
    ctrl.abort(); // corps jamais lu
  }
}

function pumpProbes() {
  while (probeActive < PROBE_PARALLEL && probeQueue.length) {
    const { url, done } = probeQueue.shift();
    probeActive++;
    probeFetch(url)
      .then(done)
      .finally(() => {
        probeActive--;
        pumpProbes();
      });
  }
}

function probeLink(url) {
  const hit = probeCache.get(url);
  if (hit && Date.now() - hit.at < PROBE_TTL_MS) return Promise.resolve(hit.ok);
  if (probing.has(url)) return probing.get(url);
  const p = new Promise((done) => {
    probeQueue.push({ url, done });
    pumpProbes();
  }).then((ok) => {
    probing.delete(url);
    probeCache.delete(url);
    probeCache.set(url, { ok, at: Date.now() });
    if (probeCache.size > PROBE_MAX) probeCache.delete(probeCache.keys().next().value);
    return ok;
  });
  probing.set(url, p);
  return p;
}

// ---- Page de liens ----

const pickerMemory = new Map(); // repli si storage.session manque

// Liens de la page (ou de la sélection) du cadre `frameId` → page de choix dans un nouvel onglet
async function openPicker(tab, selection, frameId) {
  let data;
  try {
    data = await api.tabs.sendMessage(tab.id, { type: "fluxdl-collect", selection }, { frameId: frameId ?? 0 });
  } catch {
    notify(t("notifReloadPage"));
    return;
  }
  const links = cleanLinks(data?.links);
  const id = crypto.randomUUID();
  const page = typeof data?.page === "string" && isHttp(data.page) ? data.page : "";
  const entry = { links, page, title: typeof data?.title === "string" ? data.title.slice(0, 300) : "" };
  if (api.storage.session) await api.storage.session.set({ ["pick-" + id]: entry });
  else pickerMemory.set(id, entry);
  await api.tabs.create({ url: api.runtime.getURL("picker.html") + "#" + id, index: tab.index + 1 });
}

function isLink(url) {
  return isHttp(url) || /^magnet:\?/i.test(url);
}

function cleanLinks(raw) {
  if (!Array.isArray(raw)) return [];
  const seen = new Set();
  const out = [];
  for (const l of raw) {
    if (!l || typeof l.url !== "string" || l.url.length > MAX_URL || !isLink(l.url) || seen.has(l.url)) continue;
    seen.add(l.url);
    out.push({ url: l.url, text: typeof l.text === "string" ? l.text.slice(0, 200) : "", media: l.media === true, img: l.img === true, dl: l.dl === true });
    if (out.length >= MAX_LINKS) break;
  }
  return out;
}

async function pickerData(id) {
  if (typeof id !== "string" || !/^[0-9a-f-]{36}$/.test(id)) return null;
  const key = "pick-" + id;
  if (api.storage.session) {
    const got = await api.storage.session.get(key);
    return got[key] ?? null;
  }
  return pickerMemory.get(id) ?? null;
}

async function onMenuClick(info, tab) {
  if (info.menuItemId === MENU_VIDEO) {
    const site = videoPageSite(info.pageUrl);
    if (!site) {
      notify(t("notifNotVideoPage"));
      return;
    }
    if ((await sendVideo(info.pageUrl, site, tab)).state === "ok") notify(t("notifVideoSent"));
    return;
  }
  if (info.menuItemId === MENU_PAGE || info.menuItemId === MENU_SELECTION) {
    if (tab?.id >= 0) openPicker(tab, info.menuItemId === MENU_SELECTION, info.frameId);
    return;
  }
  if (info.menuItemId !== MENU_LINK && info.menuItemId !== MENU_MEDIA) return;
  const url = info.menuItemId === MENU_LINK ? info.linkUrl : info.srcUrl;
  if (!isHttp(url)) {
    notify(t("notifUnsupported"));
    return;
  }
  await sendManual(url, { referrer: info.pageUrl, title: tab?.title });
}
api.contextMenus.onClicked.addListener((info, tab) => whileSending(() => onMenuClick(info, tab)));

// Liens choisis dans la page de choix ; référent et cookies seulement pour ceux du même site que
// la page.
async function manyItems(urls, referrer, settings) {
  const page = isHttp(referrer) ? referrer : "";
  const items = [];
  for (const url of urls.slice(0, MAX_LINKS)) {
    if (typeof url !== "string" || url.length > MAX_URL || !isLink(url)) continue;
    const item = { url };
    if (page && isHttp(url) && sameSite(url, page)) {
      item.referrer = page;
      const cookies = await cookiesFor(url, settings);
      if (cookies) item.cookies = cookies;
    }
    items.push(item);
  }
  return items;
}

// → appli en un envoi (/add-many, ~1,5 Mo au plus par envoi). Appli sans /add-many (404) : state
// « old », la page envoie un par un.
const MANY_BYTES = 1500000;
async function sendMany(urls, referrer) {
  if (!Array.isArray(urls)) return { error: "url" };
  const settings = await getSettings();
  const items = await manyItems(urls, referrer, settings);
  if (!items.length) return { state: "bad", sent: 0 };
  let sent = 0;
  while (sent < items.length) {
    const batch = [];
    let size = 20;
    while (sent + batch.length < items.length && batch.length < MAX_LINKS) {
      const one = JSON.stringify(items[sent + batch.length]).length + 1;
      if (batch.length && size + one > MANY_BYTES) break;
      batch.push(items[sent + batch.length]);
      size += one;
    }
    const res = await callApp("/add-many", { items: batch }, settings);
    if (res.state !== "ok") return { state: res.status === 404 ? "old" : res.state, status: res.status, sent };
    sent += batch.length;
  }
  return { state: "ok", sent };
}

// Images choisies → un seul .cbz, fait par l'appli (0.2.19 au moins : une appli plus ancienne
// ignorerait la demande et prendrait les images une par une). Un seul envoi (l'appli refuse
// au-delà de 2 Mio) : cookies en valeurs distinctes ; trop gros malgré tout → « toobig ».
const CBZ_APP = "0.2.19";
const CBZ_BYTES = 2000000;
async function sendCbz(urls, referrer, name) {
  if (!Array.isArray(urls)) return { error: "url" };
  const settings = await getSettings();
  const app = await ping(settings);
  if (app.state !== "ok") return { state: app.state, sent: 0 };
  if (compareVersions(app.data?.version, CBZ_APP) < 0) return { state: "oldapp", sent: 0 };
  const items = (await manyItems(urls, referrer, settings)).filter((i) => isHttp(i.url));
  if (!items.length) return { state: "bad", sent: 0 };
  const cookies = [...new Set(items.map((i) => i.cookies).filter(Boolean))];
  const of = items.map((i) => (i.cookies ? cookies.indexOf(i.cookies) : null));
  items.forEach((i) => delete i.cookies);
  const body = { items, cbz: { name: String(name || "").slice(0, 200), cookies, of } };
  if (new TextEncoder().encode(JSON.stringify(body)).length > CBZ_BYTES) return { state: "toobig", sent: 0 };
  const res = await callApp("/add-many", body, settings);
  if (res.state !== "ok") return { state: res.state, status: res.status, sent: 0 };
  return res.data?.status === "cbz" ? { state: "ok", sent: items.length } : { state: "oldapp", sent: 0 };
}

// ---- Messages du script de contenu et de la page de liens ----

function fromOwnPage(sender) {
  return typeof sender.url === "string" && sender.url.startsWith(api.runtime.getURL(""));
}

async function handleMessage(msg, sender) {
  if (sender.id !== api.runtime.id || !msg || typeof msg !== "object") return { error: "bad" };
  const fromTab = !!sender.tab && !fromOwnPage(sender);
  switch (msg.type) {
    case "fluxdl-config": {
      const s = await getSettings();
      return { floatButton: !!s.floatButton, exts: [...new Set([...FILE_EXTS, ...parseList(s.extensions)])] };
    }
    case "fluxdl-add": {
      if (typeof msg.url !== "string" || msg.url.length > MAX_URL || !isHttp(msg.url)) return { error: "url" };
      if (fromTab) {
        // Référent = adresse réelle du cadre (pas celle que la page prétend)
        const title = typeof msg.title === "string" ? msg.title.slice(0, 300) : "";
        return { state: await sendManual(msg.url, { referrer: sender.url, title }) };
      }
      if (!fromOwnPage(sender)) return { error: "sender" };
      // Page de liens : pas de repli navigateur (des dizaines de fichiers), l'état revient à la page
      const referrer = typeof msg.referrer === "string" ? msg.referrer : "";
      const res = await sendToApp(msg.url, { referrer }, await getSettings());
      return { state: res.state, status: res.status };
    }
    case "fluxdl-probe": {
      // Bouton flottant : le lien survolé donne-t-il vraiment un fichier ?
      if (!fromTab || typeof msg.url !== "string" || msg.url.length > MAX_URL || !isHttp(msg.url)) return { error: "url" };
      if (!(await getSettings()).floatButton) return { ok: false };
      return { ok: await probeLink(msg.url) };
    }
    case "fluxdl-video": {
      // Bouton près du lecteur : page de vidéo d'un site connu, du même site que l'onglet
      if (!fromTab || typeof msg.url !== "string" || msg.url.length > MAX_URL) return { error: "url" };
      const site = videoPageSite(msg.url);
      if (!site || videoSiteOf(sender.url) !== site) return { error: "url" };
      const res = await sendVideo(msg.url, site, sender.tab);
      return { state: res.state, status: res.status, reason: res.reason };
    }
    case "fluxdl-add-many": {
      if (!fromOwnPage(sender)) return { error: "sender" };
      return sendMany(msg.urls, typeof msg.referrer === "string" ? msg.referrer : "");
    }
    case "fluxdl-add-cbz": {
      if (!fromOwnPage(sender)) return { error: "sender" };
      return sendCbz(msg.urls, typeof msg.referrer === "string" ? msg.referrer : "", msg.name);
    }
    case "fluxdl-open-picker": {
      // Bouton du popup : onglet actif donné par le popup
      if (!fromOwnPage(sender) || !Number.isInteger(msg.tabId)) return { error: "sender" };
      const tab = await api.tabs.get(msg.tabId).catch(() => null);
      if (!tab || !isHttp(tab.url ?? "")) {
        notify(t("notifUnsupported"));
        return { error: "tab" };
      }
      await openPicker(tab, false, 0);
      return { ok: true };
    }
    case "fluxdl-pair": {
      if (!fromOwnPage(sender)) return { error: "sender" };
      return { state: await pairOnce() };
    }
    case "fluxdl-check-update": {
      if (!fromOwnPage(sender)) return { error: "sender" };
      checkUpdate();
      return { ok: true };
    }
    case "fluxdl-picker": {
      if (!fromOwnPage(sender)) return { error: "sender" };
      return { data: await pickerData(msg.id) };
    }
    default:
      return { error: "type" };
  }
}

const SEND_TYPES = ["fluxdl-add", "fluxdl-video", "fluxdl-add-many", "fluxdl-add-cbz"];
api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  const work = () => handleMessage(msg, sender);
  (SEND_TYPES.includes(msg?.type) ? whileSending(work) : work()).then(sendResponse, () => sendResponse({ error: "internal" }));
  return true;
});

// ---- Capture automatique ----

function basename(path) {
  return (path || "").split(/[\\/]/).pop();
}

function extOf(name) {
  const clean = (name || "").split(/[?#]/)[0];
  const base = basename(clean);
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(dot + 1).toLowerCase() : "";
}

function isOwn(item) {
  const url = item.finalUrl || item.url;
  if (item.byExtensionId === api.runtime.id || ownIds.has(item.id) || ownUrls.has(item.url) || ownUrls.has(url)) {
    ownUrls.delete(item.url);
    ownUrls.delete(url);
    ownIds.delete(item.id);
    return true;
  }
  return false;
}

function shouldCapture(item, settings) {
  const url = item.finalUrl || item.url;
  // blob:, data:, file:… : l'appli ne peut pas les télécharger
  if (!isHttp(url)) return false;
  if (item.byExtensionId) return false; // lancé par une autre extension
  if (!settings.autoCapture) return false;
  const hosts = [hostOf(url), hostOf(item.referrer)];
  if (hosts.some((h) => hostInList(h, settings.denySites))) return false;
  if (settings.captureAll || hosts.some((h) => hostInList(h, settings.allowSites))) return true;
  const size = item.totalBytes > 0 ? item.totalBytes : item.fileSize > 0 ? item.fileSize : 0;
  if (size && size >= settings.thresholdMB * 1024 * 1024) return true;
  const exts = parseList(settings.extensions);
  if (!exts.length) return false;
  let urlPath = "";
  try {
    urlPath = new URL(url).pathname;
  } catch {
    // URL illisible
  }
  return [extOf(item.filename), extOf(urlPath)].some((e) => e && exts.includes(e));
}

// Envoie à l'appli ; vrai seulement si l'appli a confirmé (le navigateur doit alors abandonner)
async function handOver(item, settings) {
  const url = item.finalUrl || item.url;
  // probe : l'appli vérifie d'abord que le lien donne bien le fichier (sinon le navigateur le garde)
  const res = await sendToApp(url, { referrer: item.referrer, filename: basename(item.filename) || undefined, probe: true }, settings);
  if (res.state === "ok") return true;
  flagBadge();
  const msg = { rate: "notifRateLimited", kept: "notifAppKept" }[res.state] ?? "notifKeptInBrowser";
  notify(t(msg), true);
  return false;
}

async function dropBrowserCopy(id) {
  try {
    await api.downloads.cancel(id);
  } catch {
    // déjà fini
  }
  try {
    await api.downloads.erase({ id });
  } catch {
    // déjà supprimé
  }
}

if (api.downloads.onDeterminingFilename) {
  // Chrome/Edge : appelé après les redirections (finalUrl connu) et avant que le fichier soit
  // enregistré ; le navigateur attend notre réponse (suggest), l'appli a donc le temps de confirmer.
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    if (isOwn(item)) {
      suggest();
      return;
    }
    whileSending(async () => {
      const settings = await getSettings();
      if (shouldCapture(item, settings) && (await handOver(item, settings))) {
        await dropBrowserCopy(item.id);
        try {
          suggest();
        } catch {
          // téléchargement déjà annulé
        }
        return;
      }
      suggest();
    }).catch(() => {
      try {
        suggest();
      } catch {
        // rien
      }
    });
    return true; // réponse asynchrone
  });
} else {
  // Firefox : pas d'onDeterminingFilename ; pause pendant la question à l'appli
  api.downloads.onCreated.addListener((item) => whileSending(async () => {
    if (isOwn(item) || item.state !== "in_progress") return;
    const settings = await getSettings();
    if (!shouldCapture(item, settings)) return;
    let paused = false;
    try {
      await api.downloads.pause(item.id);
      paused = true;
    } catch {
      // non suspendable : on continue quand même
    }
    if (await handOver(item, settings)) {
      await dropBrowserCopy(item.id);
    } else if (paused) {
      api.downloads.resume(item.id).catch(() => {});
    }
  }));
}
