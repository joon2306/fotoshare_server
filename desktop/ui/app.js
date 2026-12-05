// Staff window. Talks to the Rust side through Tauri commands; no network calls of its own.
(function () {
  const invoke = window.__TAURI__.core.invoke;
  const PAGE_SIZE = 200;
  const videoGroups = new Map();
  const thumbnails = new Map();
  let refreshing = false;

  const visibleThumbnails = new IntersectionObserver((entries) => {
    for (const { target, isIntersecting } of entries) {
      if (!isIntersecting) continue;
      visibleThumbnails.unobserve(target);
      loadThumbnail(target);
    }
  }, { rootMargin: "160px" });

  const $ = (id) => document.getElementById(id);

  function localTime(iso) {
    if (!iso) return "never";
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return "never";
    return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  }

  function formatBytes(bytes) {
    if (!bytes) return "unknown";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
      value /= 1024;
      unit += 1;
    }
    return `${value.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
  }

  function setChip(text, kind) {
    const chip = $("state");
    chip.textContent = text;
    chip.className = `chip ${kind || ""}`;
  }

  function element(tag, text, className) {
    const node = document.createElement(tag);
    if (text != null) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function localDateTime(iso) {
    return new Date(iso).toLocaleString([], {
      month: "short", day: "numeric", hour: "2-digit", minute: "2-digit",
    });
  }

  function capturedCount(count) {
    return count + (count === 1 ? " video captured" : " videos captured");
  }

  function renderProblems(dashboard) {
    const message = dashboard.networkWarning || "";
    const network = $("network-warning");
    network.hidden = !message;
    network.textContent = message;
    const items = [dashboard.error, dashboard.storageMessage, ...dashboard.warnings].filter(Boolean);
    const box = $("problems-card");
    box.hidden = !message && !items.length;
    box.classList.toggle("error", Boolean(dashboard.error));
    $("problems").hidden = !items.length;
    $("problems").replaceChildren(...items.map((text) => element("li", text)));
  }

  function renderOverview(overview) {
    const { activeEvents = [], nextEvent, connectedApps = [], pairings = [] } = overview || {};
    const eventBlocks = activeEvents.map((event) => {
      const section = element("section", null, "event");
      const times = "Starts " + localDateTime(event.start) + " · Ends " + localDateTime(event.end)
        + " · Grace ends " + localDateTime(event.graceEnd);
      section.append(element("h3", event.name), element("p", times, "muted"),
        element("p", capturedCount(event.captured) + " · " + event.shared + " shared"));
      const recorders = element("ul", null, "compact-list");
      for (const recorder of event.recorders) {
        const row = element("li", recorder.name + " · ");
        row.append(element("span", recorder.connected ? "Connected" : "Not connected",
          recorder.connected ? "positive" : "negative"));
        recorders.append(row);
      }
      section.append(recorders);
      return section;
    });
    if (!eventBlocks.length) {
      eventBlocks.push(element("p", "No event in progress", "muted"));
      if (nextEvent) eventBlocks.push(element("p", "Next event: " + nextEvent.name + " · " + localDateTime(nextEvent.start)));
    }
    $("active-events").replaceChildren(...eventBlocks);

    $("no-connected-apps").hidden = connectedApps.length > 0;
    $("connected-apps").replaceChildren(...connectedApps.map((app) => {
      const row = element("li");
      const pending = app.pendingUploads == null ? "" : " · " + app.pendingUploads + " pending";
      row.append(element("strong", app.label + " – " + app.name),
        element("span", " · connected since " + localTime(app.since) + pending, "muted"));
      return row;
    }));

    const pairingsList = $("pairings");
    const pairingsKey = JSON.stringify(pairings);
    if (pairingsList.dataset.key !== pairingsKey) {
      pairingsList.dataset.key = pairingsKey;
      $("no-pairings").hidden = pairings.length > 0;
      pairingsList.replaceChildren(...pairings.map((device) => {
        const row = element("li");
        const info = element("div");
        info.append(element("strong", device.name),
          element("div", device.label + " · " + new Date(device.pairedAt).toLocaleDateString(), "muted small"));
        const remove = element("button", "Remove", "secondary");
        remove.type = "button";
        remove.addEventListener("click", () => removeDevice(device));
        row.append(info, remove);
        return row;
      }));
    }
    return activeEvents;
  }

  function loadThumbnail(target) {
    const { id, thumbnailKey } = target.dataset;
    let cached = thumbnails.get(id);
    if (!cached || cached.key !== thumbnailKey) {
      cached = { key: thumbnailKey, data: invoke("event_thumbnail", { id }).catch(() => null) };
      thumbnails.set(id, cached);
      const requested = cached;
      cached.data.then((data) => {
        if (!data && thumbnails.get(id) === requested) thumbnails.delete(id);
      });
    }
    cached.data.then((data) => {
      if (!target.isConnected) return;
      if (data) {
        const image = element("img");
        image.alt = "Video thumbnail";
        image.src = data;
        target.replaceChildren(image);
      } else {
        // A file may change between reading the row and retrieving its thumbnail.
        target.dataset.retry = "true";
      }
    });
  }

  function makeVideoGroup() {
    const section = element("section", null, "video-group");
    const title = element("h3");
    const count = element("p", "", "muted");
    const note = element("p", "Loading videos…", "muted");
    const wrap = element("div", null, "table-wrap");
    wrap.tabIndex = 0;
    wrap.setAttribute("role", "region");
    const table = element("table");
    const head = table.createTHead().insertRow();
    for (const label of ["Thumbnail", "Recorded at", "From", "State", "Shared"]) {
      const th = element("th", label);
      th.scope = "col";
      head.append(th);
    }
    const body = table.createTBody();
    wrap.append(table);
    wrap.hidden = true;
    const more = element("button", "Show more", "show-more");
    more.type = "button";
    more.hidden = true;
    const group = { section, title, count, note, wrap, body, more, pages: 1, rowsKey: null, loading: false };
    more.addEventListener("click", () => {
      group.pages += 1;
      loadVideos(group);
    });
    section.append(title, count, note, wrap, more);
    return group;
  }

  function setVideoRows(group, videos) {
    const key = JSON.stringify(videos);
    if (group.rowsKey !== key) {
      group.rowsKey = key;
      for (const target of group.body.querySelectorAll("[data-thumbnail-key]")) {
        visibleThumbnails.unobserve(target);
      }
      group.body.replaceChildren(...videos.map((video) => {
        const row = element("tr");
        const thumbnail = element("div", "—", "thumbnail muted");
        row.insertCell().append(thumbnail);
        if (video.thumbnailKey != null) {
          thumbnail.dataset.id = video.id;
          thumbnail.dataset.thumbnailKey = video.thumbnailKey;
          visibleThumbnails.observe(thumbnail);
        }
        row.insertCell().textContent = localDateTime(video.time);
        row.insertCell().textContent = video.from;
        row.insertCell().textContent = video.ready ? "Ready" : "Processing";
        const shared = row.insertCell();
        shared.textContent = video.shared ? "Shared" : "Not shared";
        if (video.shared) shared.className = "positive";
        return row;
      }));
    }
    for (const target of group.body.querySelectorAll("[data-retry]")) {
      delete target.dataset.retry;
      visibleThumbnails.observe(target);
    }
  }

  async function loadVideos(group) {
    if (group.loading) return;
    group.loading = true;
    group.more.disabled = true;
    const folder = group.folder;
    try {
      const videos = [];
      let hasMore = false;
      for (let page = 0; page < group.pages; page += 1) {
        const result = await invoke("event_videos", { folder, offset: page * PAGE_SIZE });
        if (!group.section.isConnected || group.folder !== folder) return;
        videos.push(...result.videos);
        hasMore = result.hasMore;
        if (!hasMore) break;
      }
      // The album can change between page requests.
      const unique = [...new Map(videos.map((video) => [video.id, video])).values()];
      setVideoRows(group, unique);
      group.wrap.hidden = unique.length === 0;
      group.note.hidden = unique.length > 0;
      group.note.textContent = "No videos in this event yet.";
      group.more.hidden = !hasMore;
    } catch (error) {
      group.note.hidden = false;
      group.note.textContent = "Could not refresh videos.";
      console.error(error);
    } finally {
      group.loading = false;
      group.more.disabled = false;
      if (group.section.isConnected && group.folder !== folder) loadVideos(group);
    }
  }

  function refreshVideos(events) {
    $("captured").hidden = events.length === 0;
    const eventKeys = new Set(events.map((event) => event.key));
    for (const [key, group] of videoGroups) {
      if (eventKeys.has(key)) continue;
      for (const target of group.body.querySelectorAll("[data-thumbnail-key]")) {
        visibleThumbnails.unobserve(target);
      }
      group.section.remove();
      videoGroups.delete(key);
    }
    const container = $("video-groups");
    events.forEach((event, index) => {
      let group = videoGroups.get(event.key);
      if (!group) {
        group = makeVideoGroup();
        videoGroups.set(event.key, group);
      }
      const position = container.children[index] || null;
      if (position !== group.section) container.insertBefore(group.section, position);
      group.title.textContent = event.name;
      group.wrap.setAttribute("aria-label", "Captured videos for " + event.name);
      group.count.textContent = capturedCount(event.captured);
      group.folder = event.folder;
      loadVideos(group);
    });
    const visibleIds = new Set([...container.querySelectorAll("[data-id]")].map((row) => row.dataset.id));
    for (const id of thumbnails.keys()) {
      if (!visibleIds.has(id)) thumbnails.delete(id);
    }
  }

  function render(dashboard) {
    $("version").textContent = `Version ${dashboard.version} · port ${dashboard.port}`;
    if (dashboard.error) {
      setChip("Stopped", "bad");
    } else if (!dashboard.ready) {
      setChip("Waiting for album", "warn");
    } else {
      setChip("Running", "ok");
    }
    renderProblems(dashboard);

    const qr = $("qr");
    if (dashboard.qrSvg) {
      qr.innerHTML = dashboard.qrSvg;
      qr.classList.remove("empty");
    } else {
      qr.replaceChildren();
      const note = document.createElement("span");
      note.className = "muted";
      note.textContent = !dashboard.ready
        ? "Pairing will be available when the album is ready."
        : dashboard.address
          ? "The pairing code is temporarily unavailable."
          : "Join the booth Wi-Fi to generate a pairing code.";
      qr.appendChild(note);
    }
    $("address").textContent = dashboard.address || "";

    $("album-path").textContent = dashboard.albumPath || "";
    $("free").textContent = formatBytes(dashboard.freeBytes);
    $("updated").textContent = localTime(dashboard.generatedAt);
    const start = $("win-start");
    $("win-start-label").hidden = dashboard.startWithWindows == null;
    if (!start.disabled) start.checked = dashboard.startWithWindows === true;
    $("log-path").textContent = dashboard.logPath || "";
    $("open-log-folder").disabled = !dashboard.logPath;
    return renderOverview(dashboard.overview);
  }

  async function refresh() {
    if (refreshing) return;
    refreshing = true;
    try {
      const events = render(await invoke("dashboard"));
      refreshVideos(events);
    } catch (error) {
      setChip("Unavailable", "bad");
      console.error(error);
    } finally {
      refreshing = false;
    }
  }

  async function renew() {
    const button = $("renew");
    button.disabled = true;
    try {
      await invoke("renew_pairing");
      await refresh();
    } catch (error) {
      window.alert(String(error));
    } finally {
      button.disabled = false;
    }
  }

  async function removeDevice(device) {
    if (!window.confirm(`Remove ${device.name}? It will need to pair again.`)) return;
    try {
      await invoke("remove_device", { device: device.id });
      await refresh();
    } catch (error) {
      window.alert(`Could not remove the device: ${error}`);
    }
  }

  $("win-start").addEventListener("change", async (event) => {
    const start = event.currentTarget;
    const enabled = start.checked;
    start.disabled = true;
    try {
      await invoke("set_start_with_windows", { enabled });
    } catch (error) {
      start.checked = !enabled;
      window.alert("Could not change the Windows sign-in setting. " + error);
    } finally {
      start.disabled = false;
    }
    await refresh();
  });
  $("open-log-folder").addEventListener("click", async () => {
    try {
      await invoke("open_log_folder");
    } catch (error) {
      window.alert("Could not open the log folder. " + error);
    }
  });
  $("renew").addEventListener("click", renew);
  refresh();
  setInterval(refresh, 3000);
})();
