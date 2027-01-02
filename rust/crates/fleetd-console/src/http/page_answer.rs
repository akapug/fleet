//! The page answer: one GET or HEAD drawn to its response — the held page or its
//! read, the page's own draw, and the shell around it. Who is asking and what may be
//! written stay in `http.rs` beside `dispatch`; this is only what a page draws.
use super::*;

impl Console {
    /// The draw's own bytes, under the page: a build only where the draw did not answer from the held page.
    fn note_draw_read(&self, key: &str, from_hold: bool, mark: Option<(u64, u64)>) {
        let read = fleetd_infra::proc::thread_read_delta(mark);
        if from_hold { self.metrics.note_held_read(key, read) } else { self.metrics.note_page_read(key, read) }
    }

    /// Whether `console.village` is on right now, read live so a flip needs no restart. Off is the shipped value, so
    /// turning it off takes the key away: a file that reads and omits it says off, whatever this console started with.
    /// The start setting stands only while the file does not read.
    fn village_enabled(&self) -> bool {
        let path = self.store.global_dir().join("settings.json");
        crate::backing::read_json_document(&path, 4 << 20)
            .map_or(self.settings.village, |(doc, _)| doc.get("console.village").and_then(Value::as_bool) == Some(true))
    }

    fn village_ask(&self, path: &str, signed_in: bool) -> Option<Value> {
        let on = self.village_enabled();
        if !on || !signed_in { return None; }
        let seats = self.read_data(crate::registry::page_by_key("seats")?, "", &Map::new());
        let nodes = crate::registry::page_by_key("nodes").map(|page| self.read_data(&page, "", &Map::new()));
        let read_at = (seats.state == "ok").then(|| crate::home_work::now_s() as f64);
        crate::village::serve_page(path, on, signed_in, &seats, nodes.as_ref(), read_at)
    }

    /// How this install's `console.write_routes` differs from the list the release ships.
    fn route_gap(&self) -> String {
        let (routes, shipped) = (&self.settings.write_routes, crate::registry::default_write_routes());
        let list = |what: &str, some: Vec<&str>| if some.is_empty() { String::new() } else { format!(" It {what} {}.", some.join(", ")) };
        format!(
            "console.write_routes is not the list this release ships.{}{}",
            list("lacks", shipped.difference(routes).map(String::as_str).collect()), list("adds", routes.difference(shipped).map(String::as_str).collect()),
        )
    }

    /// Why a page draws its signed-in owner no presses here, and what to do.
    fn no_door(&self, listener: ListenerKind) -> String {
        if listener == ListenerKind::Loopback {
            return "console.write_routes is empty, so this console only reads. Ask an agent to set it back to the default.".to_owned();
        }
        format!("{} Ask an agent to set it back to the default, or press them on the computer fleet runs on.", self.route_gap())
    }

    /// Which of the Agents page's buttons its signed-in owner lacks here, why, and what to do; None when he has them all.
    fn missing_buttons(&self, listener: ListenerKind, door: bool) -> Option<String> {
        let routes = &self.settings.write_routes;
        let mut said = Vec::new();
        if !door {
            said.push(format!("Rest, Wake and Relaunch are missing here: {}", self.no_door(listener)));
        }
        if !routes.contains(post::DM) {
            said.push("Message is missing here: console.write_routes lacks /api/owner/dm. Ask an agent to add it back.".to_owned());
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn answer_page(
        &self,
        target: &Target,
        request: &HttpRequest,
        peer: IpAddr,
        listener: ListenerKind,
        who: Option<&Person>,
        device: Option<&OwnerDevice>,
        missing_worker: Option<&str>,
        unidentified: Option<&str>,
    ) -> Dispatch {
        if let Some((content_type, keep, bytes)) = asset(&target.path) {
            let manifest_at = target
                .path
                .strip_prefix("/v/")
                .map_or(target.path.as_str(), |rest| rest.find('/').map_or("", |at| &rest[at..]));
            let body = if manifest_at == "/manifest.webmanifest" { assets::manifest(&self.settings.name) } else { bytes.to_vec() };
            return Dispatch::Response(HttpResponse {
                status: 200, content_type: content_type.into(), body, extra_headers: keep.to_owned(), head_only: request.method == "HEAD",
            });
        }
        let is_json = target.query.get("format").and_then(Value::as_str) == Some("json");
        let reads = holds(who, Some(To::ReadPage));
        let renewal = device.and_then(|d| self.device_cookie(request, d, Some(To::ReadPage)));
        let on_hub = self.drawn_on_hub(listener, peer);
        let limited = on_hub && request.header("x-fleet-window").is_some();
        // Another person than the owner reads the chat, and in it what is his (`ChatPage::eyes`). Every other page tells what the
        // owner and his agents write to each other and knows no second reader: there he reads what anybody reads who is not signed in.
        let person = who.filter(|who| !Viewer::of(who).is_owner());
        let knows_him = person.is_none() || target.path == "/chat" || ["/chat/", crate::chat_image::PATH].iter().any(|at| target.path.starts_with(at));
        let by = self.chat.as_deref().map(|chat| chat.eyes(person.unwrap_or(&local_owner())));
        let owner_ok = knows_him && !limited && (renewal.is_some() || (listener == ListenerKind::Loopback && reads));
        // Only HTML gets a request-specific projection. JSON, parts and held
        // data never share controls between an owner, a reader and a window.
        let window = if limited && !is_json && !target.query.contains_key("part") {
            self.active_window(request).filter(|w| w.kind == WindowKind::Tab || self.call_reads(target))
        } else { None };
        let call = window.as_ref().filter(|w| w.kind == WindowKind::Call);
        // Who may read what the agents say and work on, on every address below: whoever may answer on On you, on his device
        // or in a window he approved, and the owner on the LAN, where lan_gate lets nobody else in.
        let signed_in = owner_ok || window.is_some() || (knows_him && listener == ListenerKind::Lan && reads);
        if target.path == crate::window_view::PATH && request.method == "GET" && signed_in && call.is_none() {
            let Some(view) = self.decisions.as_ref().and_then(|d| d.window_view()) else { return Dispatch::Response(HttpResponse::plain(404, "no such page")) };
            let seat = target.query.get("seat").and_then(Value::as_str).unwrap_or("").trim();
            let home = self.store.user_home();
            let own = home.as_deref().and_then(crate::home_path::login);
            let answer = view.look(seat, target.query.contains_key("anew"), &|screen| self.store.screened(seat, screen).map(|text| crate::home_path::drawn(text, own, false)));
            let mut response = HttpResponse::json(200, answer);
            response.extra_headers.push_str("Cache-Control: no-store\r\n");
            return Dispatch::Response(response);
        }
        if target.path.starts_with("/api") {
            if let Some(body) = self.village_ask(&target.path, signed_in && call.is_none()) {
                return Dispatch::Response(HttpResponse::json(200, body));
            }
            return Dispatch::Response(HttpResponse::plain(404, "no such page"));
        }

        // Our own calling app, for a signed-in device of the owner alone; for anyone else there is no such page.
        if let Some((mut head, file, len)) = renewal.as_ref().filter(|_| person.is_none()).and_then(|_| calls::own_download(&self.store.global_dir(), &target.path)) {
            head.head_only = request.method == "HEAD";
            return Dispatch::File(head, file, len);
        }
        // /node-history is no PAGES row: it leads to /nodes and serves the history and box-kpis documents.
        if (target.path == crate::node_history::DATA_PATH || target.path == crate::box_kpis::DATA_PATH) && !signed_in {
            return Dispatch::Response(crate::signed::refusal());
        }
        if let Some(resp) = crate::box_kpis::serve(&target.path, &self.settings, request.method == "HEAD") {
            return Dispatch::Response(resp);
        }
        if let Some(resp) = crate::node_history::serve(&target.path, &target.query, &self.settings, request.method == "HEAD") {
            return Dispatch::Response(resp);
        }
        // A picture of a chat, for whoever may read the chats' words.
        if let Some(name) = target.path.strip_prefix(crate::chat_image::PATH) {
            if !signed_in || call.is_some() { return Dispatch::Response(crate::signed::refusal()); }
            return Dispatch::Response(match self.chat.as_ref().map_or(Ok(None), |chat| chat.picture(name)) {
                Ok(Some((body, kind))) => HttpResponse {
                    status: 200, content_type: kind.into(), body, head_only: request.method == "HEAD",
                    extra_headers: "X-Content-Type-Options: nosniff\r\n".into(),
                },
                Ok(None) => HttpResponse::plain(404, "this picture is no longer kept"),
                Err(e) => HttpResponse::plain(503, &format!("the picture did not read: {e}")),
            });
        }
        let first = target.path.trim_start_matches('/').split('/').next().unwrap_or("");
        let key = if first.is_empty() { "home" } else { first };
        if let Some(loc) = (!is_json).then(|| moved_to(key, &target.query)).flatten() {
            return Dispatch::Response(HttpResponse {
                status: 302,
                content_type: "text/plain; charset=utf-8".into(),
                body: format!("Redirecting to {loc}\n").into_bytes(),
                extra_headers: format!("Location: {loc}\r\n"),
                head_only: request.method == "HEAD",
            });
        }
        let Some(page) = crate::registry::served_page(key) else {
            let main = r#"<h1>There is no page here</h1><p><a href="/">Home</a> · <a href="/map">Find</a></p>"#;
            return Dispatch::Response(HttpResponse {
                status: 404,
                content_type: "text/html; charset=utf-8".into(),
                body: crate::render::door_shell("No page", "", &self.settings.name, main).into_bytes(),
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        };
        let arg = target
            .path
            .trim_start_matches('/')
            .split_once('/')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
        if is_json && !signed_in && page.key != crate::signed::PROBE { return Dispatch::Response(crate::signed::refusal()); }
        // Chat streams an opened room, never the list.
        if page.supports_stream
            && target.query.get("stream").and_then(Value::as_str) == Some("1")
            && !arg.is_empty()
        {
            // When a seat or a private lane moves tells who is talking.
            if !signed_in { return Dispatch::Response(crate::signed::refusal()); }
            let Some(arg) = self.chat.as_deref().zip(by.as_ref()).map_or(Some(arg.clone()), |(chat, by)| chat.place(by, &arg)) else {
                return Dispatch::Response(HttpResponse::plain(404, "no such room"));
            };
            let max_events = target
                .query
                .get("max_events")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok());
            return Dispatch::Sse {
                // An agent's lane also moves when the agent speaks in its own session; that is told to whom its words are drawn.
                of: (arg, target.query.get("said").and_then(Value::as_str).and_then(|n| n.parse().ok()).filter(|_| person.is_none() && (owner_ok || (window.is_some() && call.is_none())))),
                head_only: request.method == "HEAD",
                max_events,
                call: call.and_then(|w| self.call_gate(&w.id)),
            };
        }

        let gauge = listener == ListenerKind::Loopback
            && is_loopback_peer(peer)
            && request.header(GAUGE_HEADER) == Some("1");
        let began = Instant::now();
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let cpu_mark = fleetd_infra::time::thread_cpu();
        let window_write = window.is_some() && match page.key {
            "chat" => self.chat.is_some() && self.settings.write_routes.contains(if call.is_some() { post::DM } else { post::CHAT }),
            "on-you" => self.decisions.is_some() && self.settings.write_routes.contains(post::VERDICT),
            _ => false,
        };
        let read_only = !owner_ok && !window_write;
        // A map search reads the store, the tasks, the journals, the chat and the transcripts, so whether a word is found
        // already tells: without a session none runs.
        let mut target = std::borrow::Cow::Borrowed(target);
        // A page draws his home as "~" (crate::home_path), so a path may come back so. The map's own names begin so already.
        let home = self.store.user_home();
        if let Some(home) = home.as_ref().and_then(|h| h.to_str()).filter(|_| page.key != "map" && target.query.values().any(|v| v.as_str().is_some_and(|s| s.starts_with("~/")))) {
            for v in target.to_mut().query.values_mut() {
                if let Some(rest) = v.as_str().and_then(|s| s.strip_prefix('~')).filter(|rest| rest.starts_with('/')) { *v = Value::from(format!("{home}{rest}")); }
            }
        }
        let own = home.as_deref().and_then(crate::home_path::login);
        let shown = |html: String| crate::home_path::drawn(html, own, !signed_in);
        // Signed in, Chat opens on the agents he talks to (ChatPage::his_agents orders them); signed out, on the rooms.
        if page.key == "chat" && signed_in && call.is_none() && !is_json { target.to_mut().query.insert("his".into(), Value::from("1")); }
        let unsearched = page.key == "map" && !signed_in && target.to_mut().query.remove("q").is_some();

        // Handle `?part=<name>` (e.g. `/signing?part=receipts`), always fresh & uncached.
        if let Some(part) = target.query.get("part").and_then(Value::as_str) {
            if page.parts.contains(&part) {
                let mut data = self.read_part(page, part);
                if !signed_in && is_json { crate::signed::probe(&mut data, own); } else if !signed_in { crate::signed::hide(&mut data); }
                if read_only {
                    make_read_only(&mut data);
                }
                let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
                let read_key = format!("{}.{part}", page.key);
                self.metrics.note_page_wall(&read_key, spent_ms, Some(0.0), gauge, false);
                self.metrics
                    .note_page_read(&read_key, fleetd_infra::proc::thread_read_delta(read_mark));
                if is_json {
                    return Dispatch::Response(HttpResponse {
                        status: 200,
                        content_type: "application/json; charset=utf-8".into(),
                        body: render_json_envelope(page, &data),
                        extra_headers: String::new(),
                        head_only: request.method == "HEAD",
                    });
                }
                let html = shown(render_part_html(page, part, &data, &self.settings, &target.query));
                return Dispatch::Response(HttpResponse {
                    status: 200,
                    content_type: "text/html; charset=utf-8".into(),
                    body: html.into_bytes(),
                    extra_headers: String::new(),
                    head_only: request.method == "HEAD",
                });
            }
        }

        let ttl_s = self.settings.effective_ttl_s(page.key, gauge);
        let asked = held_query(page, &target.query);
        let cache_key = page_cache_key(page, &arg, &asked);
        let signing_fresh = page.key == "signing"
            && (target.query.contains_key("entry") || target.query.contains_key("land"));
        // The hold is the owner's page: what another person reads is read for him alone, and never kept for anybody.
        let held = ttl_s > 0.0 && !(is_json && page.key == "chat") && !signing_fresh && person.is_none();
        let built_at = UtcTimestamp::now();
        let mut looked_ms = 0;
        if held && page.key == "landed" { self.seed_landed(); }
        let (mut data, mut gen, read_at, from_hold, cold_fill) = if held {
            // A new install's first visit (`skip_empty = !gauge`): a held read that found nothing is re-read on
            // visit, and concurrent cold misses coalesce atomically across read_data -> PageCache::put.
            let moved = |facts: &Map<String, Value>| page.key == "chat" && self.chat.as_ref().is_some_and(|c| c.moved(facts, &arg));
            let looked = match self.cache.lookup_cold(&cache_key, ttl_s, !gauge && !matches!(page.key, "landed" | "home"), !is_json) {
                ColdLookup::Fresh(cached, _) if moved(&cached.facts) => ColdLookup::Miss,
                ColdLookup::Stale { data: cached, claim, .. } if moved(&cached.facts) => {
                    if let Some(claim) = claim { self.cache.cancel_fill(&cache_key, claim); }
                    ColdLookup::Miss
                }
                kept => kept,
            };
            looked_ms = began.elapsed().as_millis();
            match looked {
                ColdLookup::Fresh(cached, gen) => {
                    let at = self.cache.read_at(&cache_key);
                    (cached, gen, at, true, false)
                }
                ColdLookup::Stale { data: cached, generation, claim } => {
                    let at = self.cache.read_at(&cache_key);
                    if let Some(claim) = claim {
                        self.spawn_background_fill(page, cache_key.clone(), claim, arg.clone(), asked.into_owned());
                    }
                    (cached, generation, at, true, false)
                }
                ColdLookup::Lead(guard) => {
                    let inline_cold = std::cell::Cell::new(false);
                    let fresh = Held::from(self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)));
                    let gen = guard.commit(fresh.clone());
                    (fresh, gen, built_at, false, true)
                }
                ColdLookup::Miss => {
                    let inline_cold = std::cell::Cell::new(false);
                    let fresh = Held::from(self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)));
                    let gen = if !is_json { self.cache.put(cache_key.clone(), fresh.clone()) } else { 0 };
                    (fresh, gen, built_at, false, true)
                }
            }
        } else {
            let inline_cold = std::cell::Cell::new(false);
            let data = match (&self.chat, &by) {
                (Some(chat), Some(by)) if person.is_some() && page.key == "chat" => chat_data(chat.read_as(by, &arg, &asked, &self.settings)),
                _ => self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)),
            };
            (data.into(), 0, None, false, inline_cold.get())
        };
        // Keep the expensive backing reads under the page TTL, never the board or its age.
        // As on Home, enrich each draw after the hold and do not reuse a previous JSON encoding.
        if page.key == "capacity" || (self.live.op.is_some() && matches!(page.key, "quota" | "plan")) {
            let board_ttl = self.settings.effective_ttl_s("seats", gauge);
            let base = data.into_inner();
            data = match page.key {
                "quota" => crate::live::quota(base, &self.live, &self.board_cache, board_ttl),
                "capacity" => crate::live::capacity(base, &self.live, &self.board_cache, board_ttl, &self.store.global_dir(), &self.settings),
                _ => crate::live::plan(base, &self.live, &self.board_cache, board_ttl),
            }
            .into();
            gen = 0;
        }
        if signed_in && page.key == "work" && !is_json && target.query.get("tab").and_then(Value::as_str) == Some("unify") {
            data.facts.insert("unify".into(), crate::work_page::unify_fact(&self.store.global_dir(), &self.settings));
            gen = 0;
        }
        if page.key == "work" && !is_json && target.query.get("tab").and_then(Value::as_str) == Some("take") {
            // The "Who can take it" tab draws what /plan?format=json answers, read only when he opens the tab.
            if let Some(plan) = crate::registry::served_page("plan") {
                let ttl = self.settings.effective_ttl_s("seats", gauge);
                // Its tasks are Work's own, so both tabs count the same ones; the board then names who could start each.
                let mut base = self.read_data(plan, "", &Map::new());
                if self.live.op.is_some() && data.state == "ok" {
                    if let (Some(tasks), Some(plan_doc)) = (crate::work_page::open_rows_opt(&data), base.facts.get_mut("document")) {
                        crate::work_page::reconcile_plan_items(plan_doc, tasks);
                    }
                }
                let read = crate::live::plan(base, &self.live, &self.board_cache, ttl);
                let why = read.sources.iter().find_map(|s| s.why.clone());
                let doc = read.facts.get("document").filter(|_| read.state == "ok").cloned();
                if doc.is_some() || data.state != "unknown" {
                    data.facts.insert("plan".into(), doc.unwrap_or_else(|| serde_json::json!({"state": "unread", "why": why})));
                    gen = 0;
                }
            }
        }
        let mut draw = SlowDraw { page: page.key, view: ["tab", "show", "seat"].into_iter().find(|k| target.query.contains_key(*k)).map_or_else(String::new, |k| format!(", {k} {:.40}", target.query[k].as_str().unwrap_or_default().escape_debug().to_string())), began, cpu: cpu_mark, laps: vec![(if from_hold { "looked up, held" } else { "looked up, not held" }, looked_ms)] };
        let mut lap = |part| draw.lap(part);
        lap("the held page or its read");
        if page.key == "home" {
            // A held Home still reads its fresh tiles on this draw (home_work::fresh_tiles), and every draw folds its pools
            // by the board as it stands, never waiting for it, so no encoding of it is reused.
            let board = self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", gauge));
            lap("board");
            data = crate::home_work::refresh_held_home(data.into_inner(), &self.store, &self.settings, self.chat.as_deref(), self.decisions.as_deref(), &self.cache, board, from_hold).into();
            lap("own tiles and supply");
            gen = 0;
        }

        if !signed_in && is_json {
            crate::signed::probe(&mut data, own);
            gen = 0;
        } else if !signed_in {
            data = self.cache.hidden_for(&cache_key, gen, &data, hide_unsigned);
            if unsearched && data.facts.get("document").is_some_and(Value::is_object) {
                if let Some(Value::Object(map)) = data.facts.get_mut("document") {
                    map.insert("search".into(), serde_json::json!({"error": "Sign in to search: the map also reads chat, transcripts and tasks."}));
                }
            }
        }
        if read_only {
            // An HTML draw reads an absent `write` as no, so a held read with no control in it is drawn as it is, uncopied.
            if is_json || ["write", "reacts", "names", "answers"].iter().any(|k| data.facts.contains_key(*k)) { make_read_only(&mut data); }
        } else if let (Some(chat), Some(by), "chat") = (&self.chat, &by, page.key) {
            let opened = data.facts.get("room").is_some_and(Value::is_object);
            if opened { chat.controls(&mut data.facts, &self.settings, by); }
            if opened {
                if call.is_none() && person.is_none() { self.add_exchanges(&mut data.facts); }
                // A window writes what a call writes, and its search is none of that.
                if window_write { data.facts.insert("window".into(), Value::Bool(true)); data.facts.remove("find"); }
                if !self.settings.write_routes.contains(post::REACT) { data.facts.remove("reacts"); }
                if !self.settings.write_routes.contains(post::CHAT_QUIET) {
                    if let Some(Value::Object(room)) = data.facts.get_mut("room") { room.remove("mute"); }
                }
                if !self.settings.write_routes.contains(post::CHAT_VOTE) {
                    if let Some(Value::Object(room)) = data.facts.get_mut("room") { room.insert("vote_write".into(), Value::Bool(false)); }
                }
                if !self.settings.write_routes.contains(post::CHAT_TAKE_BACK) {
                    if let Some(Value::Object(room)) = data.facts.get_mut("room") { room.remove("take_back"); }
                }
            }
        } else if window_write && page.key == "on-you" {
            data.facts.insert("answers".into(), serde_json::json!(["verdict", "window"]));
            data.facts.insert("window".into(), Value::Bool(true));
        } else if page.key == "on-you" && device.is_some() && self.settings.write_routes.contains(crate::decisions::PANE_CHOOSE) {
            data.facts.insert("chooses".into(), Value::Bool(true));
        }
        // After every way above, a read-only one too: the read of a lane names every other one, also where nothing was said yet.
        if call.is_some() { window::call_page(&mut data.facts); }
        if is_json && signed_in && page.key == "chat" { self.count_presence(&mut data.facts); }
        lap("hiding");
        let status = if data.facts.contains_key("status") { data.facts.remove("status") } else { None };
        let status = status.and_then(|s| s.as_u64()).map_or(200, |s| s as u16);

        if is_json {
            let body = if gen > 0 {
                if let Some((_, bytes)) = self.cache.get_json(page.key, read_only, gen) {
                    bytes
                } else {
                    let encoded = render_json_envelope(page, &data);
                    self.cache
                        .put_json(page.key, read_only, gen, 200, encoded.clone());
                    encoded
                }
            } else {
                render_json_envelope(page, &data)
            };
            let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
            self.metrics
                .note_page_wall(page.key, spent_ms, Some(0.0), gauge, cold_fill);
            self.note_draw_read(page.key, from_hold, read_mark);
            fleetd_infra::dutyio::book(&format!("console:json:{}", page.key), None, cpu_mark);
            return Dispatch::Response(HttpResponse {
                status,
                content_type: "application/json; charset=utf-8".into(),
                body,
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        }

        let cross_nav = matches!(
            request.header("sec-fetch-site"),
            Some("cross-site" | "same-site")
        );
        let query_adv = target.query.get("advanced").and_then(Value::as_str);
        let cookie_adv = if cross_nav {
            String::new()
        } else {
            cookie_value(request.header("cookie"), "advanced")
        };
        let mut extra_headers = String::new();
        if let Some(cookie) = renewal {
            extra_headers.push_str(&format!(
                "Set-Cookie: {}\r\n",
                cookie_for_listener(&cookie, listener)
            ));
        }
        let effective_adv = if !cross_nav && matches!(query_adv, Some("0" | "1")) {
            let val = query_adv.unwrap_or("0");
            let adv = cookie_for_listener(
                &format!("advanced={val}; Path=/; SameSite=Strict; HttpOnly"),
                listener,
            );
            extra_headers.push_str(&format!("Set-Cookie: {adv}\r\n"));
            val == "1"
        } else if cookie_adv == "1" || cookie_adv == "0" {
            cookie_adv == "1"
        } else {
            false
        };

        let token = if (owner_ok || window_write)
            && !self.settings.write_routes.is_empty()
        {
            Some(self.write_token.as_str())
        } else {
            None
        };
        let chat_page = page.key == "chat" && self.chat.is_some();
        let on_you_page = page.key == "on-you" && self.decisions.is_some();
        let has_route = |rs: &[&str]| !read_only && token.is_some() && rs.iter().any(|r| self.settings.write_routes.contains(*r));
        let (can_act, can_exp, can_mod) = (has_route(ACTUATOR_ROUTES), has_route(EXPERT_ROUTES), has_route(MODEL_ROUTES));
        let can_chat = has_route(CHAT_ROUTES);
        let page_write = match page.key { "actuators" => can_act, "experts" => can_exp, "models" => can_mod, "chat" => can_chat, _ => !read_only };
        let door = match listener {
            // These two hold their own forms, so "the door" is this console itself; a console set to read only has none.
            ListenerKind::Loopback if owner_ok && matches!(page.key, "settings" | "seats" | "guards") =>
                (self.authority.signs_in_owner() && !self.settings.write_routes.is_empty()).then(|| device::CONTROLS.to_owned()),
            ListenerKind::Loopback if owner_ok => self.authority.door_url().filter(|_| !self.settings.write_routes.is_empty()),
            // Every page that draws a press of device::control_post, or the way to one, is named here.
            ListenerKind::Tailnet | ListenerKind::TailnetTls
                if owner_ok && matches!(page.key, "home" | "work" | "settings" | "guards" | "seats" | "team" | "quota" | "roster" | "capacity")
                && self.default_inline_policy() => Some(device::CONTROLS.to_owned()),
            _ => None,
        };
        if page.key == "settings" && owner_ok && !crate::live::settings_look(&target.query).words.is_empty() {
            data.facts.insert("asks".into(), Value::from(crate::guards_page::asks(&crate::estate_readers::read_guards_settings(&self.store, self.decisions.as_deref()))));
        }
        if page.key == "work" && signed_in && door.is_none() {
            let why = if owner_ok { self.no_door(listener) } else { "Open Work on a device where you are signed in.".to_owned() };
            data.facts.insert("no_door".into(), Value::from(why));
        }
        if matches!(page.key, "sessions" | "projects") && owner_ok && door.is_none() {
            let why = if self.settings.write_routes.is_empty() { self.no_door(ListenerKind::Loopback) }
                else if listener == ListenerKind::Loopback { "Changes are not set up on this computer, so this page only reads. Ask an agent to set them up.".to_owned() }
                else { "The presses of this page are on the computer fleet runs on.".to_owned() };
            data.facts.insert("no_door".into(), Value::from(why));
        }
        let tray = (page.key == "sessions").then(|| crate::pages_tail::tray_cut(&target.query, self.settings.tray_max));
        let query = tray.as_ref().unwrap_or(&target.query);
        let can_dm = !read_only && self.settings.write_routes.contains(post::DM);
        let can_picture = can_dm && self.settings.write_routes.contains(CHAT_IMAGE_PATH);
        let press = owner_ok && !read_only && token.is_some() && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
        // A fleet that never had a project has written no registry: the signed-in owner reads that as none yet, with the
        // form for the first. Everyone else, and a registry that does not read, is told it is not known.
        if page.key == "projects" && press && !target.query.contains_key("project") {
            let global = self.store.global_dir();
            if !global.join("registry.json").exists() && !fleetd_seats::team::authored_path(&global).exists() {
                data.state = "ok".into();
                data.sources.clear();
                data.facts.insert("document".into(), serde_json::json!({"projects": {}, "rows": [], "age_s": 0}));
            }
        }
        let first_look = std::cell::Cell::new(cold_fill);
        let mut main = if chat_page {
            let mut facts = data.facts.clone();
            if !read_only && call.is_none() && !facts.get("room").is_some_and(Value::is_object) {
                if let (Some(chat), Some(by)) = (&self.chat, &by) { chat.controls(&mut facts, &self.settings, by); }
                if window_write { facts.remove("find"); }
            }
            if let Some(by) = by.as_ref().filter(|_| signed_in && call.is_none()) {
                self.add_agents(&mut facts, by);
                if person.is_none() { self.add_doing(&mut facts); }
            }
            self.count_presence(&mut facts);
            Some(crate::chat::draw(&Value::Object(facts)))
        } else if on_you_page {
            // After the shared hold and JSON exits. A window approved to read
            // the page does not identify its reader as the local room owner.
            if (owner_ok || listener == ListenerKind::Lan) && crate::look::tab_on(&crate::decisions::TABS, &target.query) == "now" {
                if let Some(store) = &self.decisions { store.add_room_questions(&mut data); }
            }
            Some(crate::decisions::draw_on_you_with(&data, &self.settings, &target.query))
        } else if page.key == "health" {
            Some(crate::health_page::draw(&data, &target.query))
        } else if page.key == crate::activity_page::PAGE.key {
            Some(crate::activity_page::draw(&data, page.path, &target.query, &self.settings))
        } else if page.key == "seats" {
            let zone = crate::render::display_zone(&self.settings);
            let missing = if owner_ok { self.missing_buttons(listener, door.is_some()) } else { None };
            // One agent's page reads his private lane with it, only for him. The Team tab reads what he last asked of each agent,
            // and the lane as Chat draws it of the one he writes to (`to`).
            let wrote = std::cell::OnceCell::new();
            let lane = |seat: &str| self.chat.as_deref().map_or_else(|| serde_json::json!({"why": "The chat page is not mounted here."}), |chat| {
                let last = Map::from_iter([("last".to_owned(), Value::from("5"))]);
                let word = |k: &str| target.query.get(k).and_then(Value::as_str).unwrap_or_default();
                if word("tab") != "team" || !word("seat").is_empty() { return chat.read(&fleetd_chat::store::dm_room(seat), &last, &self.settings).1["room"].take(); }
                let mut order = chat.order_to(seat, wrote.get_or_init(|| {
                    let wrote = chat.wrote_last(&self.store.agents().unwrap_or_default());
                    let answers = self.store.answers(&wrote, self.settings.chat_quiet_days);
                    (wrote, answers)
                }), &self.settings);
                if word("to") == seat { order["talk"] = chat.talk(seat, self.store.lane_said(seat), &last, &self.settings).into(); }
                order
            });
            // An agent the list left without words (its state did not read) still has them read for its own page.
            let mut own = None;
            if let Some(seat) = target.query.get("seat").and_then(Value::as_str).filter(|_| signed_in) {
                let mut one = data.clone();
                self.store.enrich_said(&mut one, Some(seat.trim()), false);
                own = Some(one);
            }
            // Signed out nothing is read: a reason can tell of an account.
            let places = if signed_in { self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", gauge)).map(|board| crate::live::free_places(&board)) } else { Ok(Map::new()) };
            // The first look at a project on the Team tab, or at the machines on By place, reads them in the draw: a cold draw.
            let nodes = || -> Option<PageData> {
                let nodes_page = crate::registry::page_by_key("nodes")?;
                let ttl = self.settings.effective_ttl_s(nodes_page.key, gauge);
                // A read that ran out is drawn as it is and renewed beside: nobody waits here for the machines.
                Some(match self.cache.lookup_cold(nodes_page.key, ttl, false, true) {
                    ColdLookup::Fresh(held, _) => held.into_inner(),
                    ColdLookup::Stale { data, claim, .. } => {
                        if let Some(claim) = claim { self.spawn_background_fill(nodes_page, nodes_page.key.to_owned(), claim, String::new(), Map::new()); }
                        data.into_inner()
                    }
                    ColdLookup::Lead(guard) => {
                        first_look.set(true);
                        let read = Held::from(self.read_data(nodes_page, "", &Map::new()));
                        guard.commit(read.clone());
                        read.into_inner()
                    }
                    ColdLookup::Miss => self.read_data(nodes_page, "", &Map::new()),
                })
            };
            let reads = crate::pages_people_trace::SeatsReads { places: &places, tasks: &|| crate::home_work::task_rows(self.tasks.as_ref()), open_rows: &|| self.tasks.as_ref().map(|f| f()), lane: &lane, pressed: &|seat| self.decisions.as_ref().and_then(|d| d.pressed(seat)),
                chart: &|project| { first_look.set(first_look.get() || self.cache.held(&format!("team:{project}")).is_none()); self.waited_chart(project, data.facts.get("records"), self.settings.effective_ttl_s("seats", gauge)) }, owner: self.decisions.as_ref().map_or("", |d| d.owner_name()), ask_label: self.settings.owner_ask_label.trim(),
                waits: &|| self.decisions.as_ref().ok_or_else(String::new)?.waiting_titles(&self.settings).map(|all| all.into_iter().map(|(_, title, seat)| (title, seat)).collect()),
                nodes: &nodes,
                village: self.village_enabled(),
                global: Some(&self.store.global_dir()) };
            let hand = crate::look_seats::Hand { door: door.as_deref(), can_dm, can_picture, signed_in, missing: missing.as_deref(), press };
            Some(crate::pages_people_trace::draw_seats_page(own.as_ref().unwrap_or(&data), hand, &target.query, &zone, &reads))
        } else if page.key == "signing" {
            let hold_s = self.settings.signing_seats_ttl_s + self.settings.effective_ttl_s(page.key, gauge);
            Some(crate::pages_tail::draw_signing_page(&data, &target.query, &crate::render::display_zone(&self.settings), true, hold_s))
        } else if page.key == crate::due_truth::PAGE.key {
            Some(crate::due_truth::draw(&data))
        } else if page.key == "home" {
            // The tab of all tiles names no agent's words, so it reads none.
            // Where Agents would press in place so does Home; elsewhere the press is a link to the agent's own page.
            let in_place = press && (device.is_some() || self.authority.signs_in_owner());
            let hand = crate::look_seats::Hand { door: in_place.then_some(device::CONTROLS), can_dm, can_picture, signed_in, missing: None, press };
            let to = target.query.get("to").and_then(Value::as_str).unwrap_or_default();
            let going = if signed_in && crate::home_work::shows_now(&target.query) { self.going(to, hand) } else { Vec::new() };
            let set_up = if signed_in {
                // Only what reads as not done: a registry or a list of phones that does not read asks for nothing.
                let no_project = match crate::backing::read_json_document(&self.store.global_dir().join("registry.json"), 8 << 20) {
                    Ok((registry, _)) => registry["projects"].as_object().is_some_and(serde_json::Map::is_empty),
                    Err(why) => matches!(why, crate::backing::ReadError::NotFound),
                };
                let no_phone = device.is_some() && self.push.as_ref().is_some_and(|hub| !hub.ready()) && self.settings.write_routes.contains(crate::push::PATH);
                crate::look_home::to_set_up(no_project, no_phone)
            } else { String::new() };
            Some(crate::home_work::draw_home(&data, door.as_deref(), &target.query, &self.settings, signed_in.then_some(&going), &set_up))
        } else if page.key == "nodes" {
            let node_press = owner_ok && listener == ListenerKind::Loopback && token.is_some();
            // Only this page asks fab for its bookings; a tab other than Boxes draws none of them.
            let bookings = (!matches!(target.query.get("tab").and_then(Value::as_str), Some("queue" | "holds" | "readings")))
                .then(|| crate::estate_readers::card_bookings(&self.store, &self.card_bookings));
            Some(crate::nodes_page::draw(&data, &self.settings, &target.query, node_press, signed_in, bookings.as_ref()))
        } else if page.key == "map" {
            Some(crate::map_page::draw(&data, &target.query))
        } else if page.key == "rainbow-compact" {
            Some(crate::rainbow_compact::draw(&data, &self.settings))
        } else if page.key == "climbs" {
            Some(crate::climbs_page::draw(&data, signed_in, &self.settings))
        } else if matches!(page.key, "guards" | "choices") {
            Some(if page.key == "guards" { crate::guards_page::draw(&data, press) } else {
                crate::choices_page::draw(&data, press, target.query.get("project").and_then(Value::as_str).unwrap_or_default(), &crate::render::display_zone(&self.settings))
            })
        } else if page.key == "sessions" {
            Some(crate::pages_tail::draw_sessions_page(&data, door.as_deref(), query))
        } else if page.key == "projects" && crate::project_rules::asked(&target.query) && owner_ok {
            let project = target.query.get("project").and_then(Value::as_str).map(str::trim).unwrap_or_default();
            let press = press && self.settings.write_routes.contains(post::PROJECTS_RULE);
            self.chat.as_ref().zip(by.as_ref()).and_then(|(chat, by)| chat.house_rules(by, project, press)).or_else(|| Some(String::new()))
        } else if let Some(row) = (page.key == "projects").then(|| crate::pages_ops_supply::named(&data, &target.query)).flatten() {
            // The row names its repo itself: a visitor's row holds no folder to take it from.
            let repo = row["land"]["repo"].as_str().unwrap_or_default();
            let land = crate::estate_readers::last_land(&self.store, target.query["project"].as_str().unwrap_or_default().trim(), repo);
            let hand = crate::look_seats::Hand { door: door.as_deref(), can_dm, can_picture, signed_in, missing: None, press };
            let rules = owner_ok && crate::project_rules::keeps(self.shared.as_ref(), &self.store.global_dir(), target.query["project"].as_str().unwrap_or_default().trim());
            let mut body = crate::pages_ops_supply::draw_project(&data, row, land, |seat| self.chat.as_ref().is_none_or(|chat| chat.reads(seat)), hand, rules);
            // Not in shared page facts. A viewer, a LAN listener and a signed-in window are not the owner.
            if owner_ok && !crate::signed::withheld(&data) {
                if let Some(at) = body.find(crate::project_lead::HERE) {
                    let project = target.query["project"].as_str().unwrap_or_default().trim();
                    body.insert_str(at, &crate::activity_lanes::member_use::draw(&self.store.global_dir(), project, &crate::render::display_zone(&self.settings)));
                }
            }
            Some(body)
        } else if page.key == "experts" {
            let answer = if can_exp {
                self.decisions.as_ref()
                    .zip(target.query.get("ask").and_then(Value::as_str).filter(|id| !id.starts_with('-')))
                    .map(|(store, id)| crate::owner_writes::expert_answer(store, id))
                    .unwrap_or_default()
            } else { String::new() };
            Some(crate::pages_b1::draw_with(page, &data, &target.query, page_write, door.as_deref(), &answer))
        } else {
            crate::render::draw_page(page, &data, &target.query, page_write, door.as_deref(), &self.settings, signed_in)
        };
        if let Some(body) = &mut main {
            // Inside the sheet, under the sections; the board's chart stays the first thing on its page.
            // On You says it on each card.
            if let Some(line) = crate::signed::line(&data).filter(|_| !on_you_page) {
                let sheet = body.find("<section class=\"sheet\"").and_then(|at| body[at..].find('>').map(|end| at + end + 1));
                body.insert_str(if page.key == crate::activity_page::PAGE.key { body.len() } else { sheet.unwrap_or(0) }, line);
            }
            let may = !read_only && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
            // What he searched for or opened comes first, so there the table stays away.
            let looks = ["q", "setting", "area", "changed", "page"].iter().any(|k| target.query.get(*k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty()));
            if page.key == "settings" && owner_ok && !looks && target.query.get("product").and_then(Value::as_str) != Some("fab") {
                if let Some(hub) = &self.push {
                    body.push_str(&hub.notice_table());
                }
                let push_key = self.push.as_ref().filter(|_| device.is_some() && token.is_some() && self.settings.write_routes.contains(crate::push::PATH)).map(|h| h.public_key_b64());
                let door = self.authority.door_url().filter(|_| device.is_none());
                let here = crate::places::Here { device: device.map(|d| d.name.as_str()), door: door.as_deref(), push_key,
                    speaks: self.chat.as_ref().is_some_and(|c| c.speaks(&self.settings)) };
                let probed: Result<Vec<Value>, String>;
                let programs = match data.facts.get("programs").and_then(Value::as_array) {
                    Some(list) => Ok(list.as_slice()),
                    None => {
                        probed = crate::places::programs(&self.store);
                        probed.as_deref().map_err(String::as_str)
                    }
                };
                // Under the find box, which a phone would not show him below these lines. A page that did not read has none.
                let at = body.find(crate::pages_tail::FIND_END).map_or(0, |at| at + crate::pages_tail::FIND_END.len());
                body.insert_str(at, &crate::places::draw(&here, programs));
            }
            // Beside an open setting's form, what its history offers to put back: read at the press, for him alone.
            if let (true, Some(asked), Some(at)) = (page.key == "settings" && owner_ok && door.is_some(), target.query.get("setting").and_then(Value::as_str), body.find(crate::pages_tail::SET_ROW)) {
                let ledger = self.store.global_path("settings-changes.jsonl");
                // Asked of the product the press writes through.
                let end = self.decisions.as_ref().and_then(|d| crate::owner_writes::settings_product(d).ok()).and_then(|p| p.lookup(asked, None)).and_then(|(_, source)| crate::pages_tail::end_of(&source));
                body.insert_str(at + crate::pages_tail::SET_ROW.len(), &crate::pages_tail::earlier_values(&data, asked, &ledger, self.decisions.as_ref().map_or("", |d| d.owner_name()), &crate::render::display_zone(&self.settings), end));
            }
            if let (true, Some(at), Some(d)) = (page.key == "capacity" && owner_ok && may, body.find(crate::capacity_page::POOLS), self.decisions.as_ref()) {
                body.insert_str(at, &crate::spend::draw(d, &data, &crate::render::display_zone(&self.settings)));
            }
            // The form this address asks for, before the rest of its page.
            if owner_ok && may && !(page.key == "projects" && crate::pages_ops_supply::no_project(&data, &target.query).is_some()) {
                let read = |path: &str, param: &str| self.authority.device_read(path, param);
                let cap = self.decisions.as_ref().map(|d| crate::owner_forms::CapClock::new(crate::owner_reads::cap_zone(d)));
                if let Some(panel) = crate::owner_forms::panel(page.key, query, device.is_none(), &read, cap) {
                    let sheet = body.find("<section class=\"sheet\"").and_then(|at| body[at..].find('>').map(|end| at + end + 1));
                    // A project's forms are set once, so they stand in the fold at the end of its page.
                    let fold = body.find(crate::pages_ops_supply::SET_ONCE).map(|at| at + crate::pages_ops_supply::SET_ONCE.len());
                    body.insert_str(fold.or(sheet).unwrap_or(0), &panel);
                }
            }
            if page.key == "projects" && press && !target.query.contains_key("project") {
                for (mark, open) in [(crate::pages_ops_supply::ADD_FIRST, true), (crate::pages_ops_supply::ADD_MORE, false)] {
                    *body = body.replace(mark, &crate::pages_ops_supply::add_form(open));
                }
            }
            if page.key == "projects" && press && body.contains(crate::project_lead::HERE) {
                if let (Some(store), Some(project)) = (self.decisions.as_ref(), target.query.get("project").and_then(Value::as_str)) {
                    let project = project.trim();
                    let (offer, pending) = crate::project_lead::offer(store, project, |seat| self.chat.as_ref().is_some_and(|chat| chat.unheard(seat)));
                    *body = body.replace(crate::project_lead::HERE, &offer);
                    if let Some((seat, after)) = pending {
                        let write = format!(r#"<form id="write" data-write="dm" data-seat="{}""#, crate::render::esc(&seat));
                        *body = body.replace(&write, &format!(r#"<p class="sub">It reads this once it has {after}.</p>{write}"#));
                    }
                }
            }
            if page.key == "seats" && device.is_some() && !read_only && self.settings.write_routes.contains(crate::decisions::PANE_PRESS) {
                let seat = target.query.get("seat").and_then(Value::as_str).unwrap_or_default().trim();
                *body = body.replace(crate::look_seats::WINDOW_PRESS, &crate::look_seats::window_press(seat));
            }
            if press && matches!(page.key, "projects" | "seats") && body.contains(crate::stop_press::HERE) {
                use crate::stop_press::Whom;
                let named = |key: &str| target.query.get(key).and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
                let whom = match (named("seat").filter(|_| page.key == "seats"), named("project")) {
                    (Some(seat), _) => Some(Whom::Seat(seat)),
                    (None, Some(project)) => Some(Whom::Project(project)),
                    // A project's page that names none draws no button for all.
                    (None, None) => (page.key == "seats").then_some(Whom::All),
                };
                if let (Some(store), Some(whom)) = (self.decisions.as_ref(), whom) {
                    *body = body.replace(crate::stop_press::HERE, &crate::stop_press::draw(store, page.key, whom, target.query.contains_key("stop")));
                }
            }
            // Where the project's page shows the step that starts this agent, its own page links there and names no command.
            if page.key == "seats" && press {
                if let (Some(store), Some(seat)) = (self.decisions.as_ref(), target.query.get("seat").and_then(Value::as_str)) {
                    let said = crate::pages_people_trace::reason_html(&crate::backing::never_started_reason(seat), 160);
                    let record = body.contains(&said).then(|| fleetd_seats::record::record_read(store.state_root(), seat).ok().flatten()).flatten();
                    let project = record.as_ref().and_then(|r| r.get("project")?.as_str());
                    if let Some(project) = project.filter(|p| crate::project_lead::offer(store, p, |_| false).1.is_some_and(|(own, after)| own == seat && after == "started")) {
                        let link = format!(r#"Added and never started. <a href="/projects?project={}">Start it on its project's page</a>."#, crate::pages_b2::qenc(project));
                        *body = body.replace(&said, &link);
                    }
                }
            }
            if owner_ok && matches!(page.key, "home" | "on-you") {
                let away = self.decisions.as_ref().map(|d| d.read_posture()["away"].take());
                // On You opens with what waits for him.
                let at = if on_you_page { body.len() } else { 0 };
                body.insert_str(at, &away_line(device.is_some(), away.as_ref().filter(|_| may)));
                body.insert_str(at, &unmapped_note(device.map_or(&[], |d| &d.unmapped)));
            } else if matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
                && read_only
                && !on_hub
                && self.owner_device.is_some()
            {
                let entry = match (device, missing_worker, unidentified) {
                    (Some(_), _, _) => Entry::Device,
                    (None, Some(worker), _) => Entry::Unproven(worker),
                    (None, None, Some(why)) => Entry::Unidentified(why),
                    (None, None, None) => Entry::Viewer,
                };
                let at = if page.key == crate::activity_page::PAGE.key || page.key == "signing" { body.len() } else { 0 };
                body.insert_str(at, &sign_in_card(entry, None));
                body.insert_str(if on_you_page { body.len() } else { at }, &unmapped_note(device.map_or(&[], |d| &d.unmapped)));
            }
            if who.is_none() && read_only && window.is_none() && matches!(page.key, "home" | "on-you") { body.insert_str(0, &self.linked_card()); }
        }
        let script = if chat_page { CHAT_SCRIPT.as_str() }
            else if on_you_page && !read_only && token.is_some() { DECIDE_SCRIPT.as_str() }
            else if page.key == "seats" { if !read_only && token.is_some() { SEATS_SCRIPT.as_str() } else { SHELL_SCRIPT.as_str() } }
            else if page.key == "home" { HOME_SCRIPT.as_str() }
            else if page.key == "nodes" { NODES_SCRIPT.as_str() }
            else { SHELL_SCRIPT.as_str() };
        let script = assets::script(script, page, main.as_deref());
        let card = target.query.get("card").and_then(Value::as_str).filter(|c| {
            !c.is_empty()
                && c.len() <= 128
                && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        });
        let rendered_token = if matches!(page.key, "actuators" | "experts" | "models" | "chat") && !page_write {
            None
        } else {
            token
        };
        lap("drawn");
        // The forms' look goes with a page that holds one, and with his Agents page: a row's buttons make one, and the row comes later.
        let presses = main.as_deref().is_some_and(|m| m.contains(" data-press=\"") || (page.key == "seats" && (rendered_token.is_some() || m.contains(" data-act=\""))) || (page.key == "home" && m.contains("data-act=\"resume\"")));
        let style = assets::style(page, main.as_deref(), chat_page, on_you_page, presses);
        // The theme, chosen by anybody who reads, is kept in the browser for a year.
        let asked = target.query.get("theme").and_then(Value::as_str).filter(|_| !cross_nav).and_then(crate::render::theme_key);
        if let Some(key) = asked {
            let kept = cookie_for_listener(&format!("theme={key}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly"), listener);
            extra_headers.push_str(&format!("Set-Cookie: {kept}\r\n"));
        }
        let theme = asked.or_else(|| crate::render::theme_key(&cookie_value(request.header("cookie"), "theme"))).unwrap_or("");
        // No draw waits for the walk of the rooms: the last count, and a new walk beside.
        // Another person's is counted for him at his draw: the hold is the owner's.
        let unread = match (&self.chat, &by) {
            (Some(chat), Some(by)) if person.is_some() => Some(chat.unread_summary(by, self.settings.chat_unread_cap, &Mutex::default())),
            (chat, _) => { let held = chat.as_deref().and_then(|c| c.unread_held(&self.unread_cache)); self.renew_unread(); held }
        };
        lap("unread");
        let chat_badge = unread.as_ref().and_then(UnreadSummary::badge);
        let total = unread.as_ref().map(UnreadSummary::total);
        let mentions = unread.as_ref().map_or(0, |u| u.mentions);
        let beacon = (unread.as_ref().map_or(0, |u| u.unread as u64), mentions as u64);
        let badge_pair = chat_badge.as_deref().map(|b| [("chat", b)]);
        let render_opts = RenderOptions {
            write_token: rendered_token,
            advanced: effective_adv, read_only, main: main.as_deref(), style: &style, script: &script,
            reading_only_notice: on_hub && !owner_ok && window.is_none(), beacon,
            card,
            // The seat activity graph page (always served; not a PAGES row).
            extras: &[&crate::activity_page::PAGE][..],
        };
        let hub_https = self.hub_https_base();
        // An install that set its own list keeps it through an upgrade, and each button the new release adds would be left
        // out in silence. Agents names its own buttons; an empty list is the owner's choice of a console that only reads.
        let routes = &self.settings.write_routes;
        let missing = (owner_ok && page.key != "seats" && !routes.is_empty() && !crate::registry::default_write_routes().is_subset(routes))
            .then(|| format!("Some buttons are missing here: {} Ask an agent to set it back to the default.", self.route_gap()));
        let meta = ShellMeta {
            missing: missing.as_deref(),
            // The direct TCP listener serves HTTP; never infer transport from a Host or forwarding header.
            tailnet_http: listener == ListenerKind::Tailnet,
            hub_https: hub_https.as_deref(),
            https_off: self.https_off(),
            // A draw over the last front's agents is dated as they were read.
            stamp: Some(Stamp::from_page_data(&data, data.facts.get("kept_at").and_then(Value::as_f64).and_then(|at| UtcTimestamp::from_unix_parts(at as i64, 0)).or(read_at), built_at)),
            beacon: total.as_deref(), mentions,
            theme,
            badges: badge_pair.as_ref().map_or(&[], |pair| pair.as_slice()),
            window_ttl: (render_opts.reading_only_notice && self.windows_enabled()).then(|| self.window_ttl()),
            approved_window: window.as_ref().map(|a| (a.device.as_str(), a.until)),
        };
        let mut html = shown(render_html_with_meta(page, &data, &self.settings, render_opts, meta));
        if owner_ok && device.is_some() && person.is_none() {
            self.add_call_line(&mut html);
        }
        if signed_in && !gauge && status == 200 { self.count_open(page.key, request); }
        let weight = page_weight(&html);
        self.metrics.record_overweight(page.key, over_budget(&self.settings.budgets, page.key, &weight));
        self.metrics.note_page_wall(page.key, began.elapsed().as_secs_f64() * 1000.0, Some(0.0), gauge, first_look.get());
        self.note_draw_read(page.key, from_hold, read_mark);
        fleetd_infra::dutyio::book(&format!("console:draw:{}", page.key), None, cpu_mark);
        Dispatch::Response(HttpResponse {
            status, content_type: "text/html; charset=utf-8".into(),
            body: html.into_bytes(), extra_headers, head_only: request.method == "HEAD",
        })
    }

    /// While a phone call is up: the line at the top of a page of his signed-in device, with what ends the call. With none
    /// up the page gets nothing. console_call.js keeps its time and takes it away when the call is over.
    fn add_call_line(&self, html: &mut String) {
        let (Some(since), Some(main)) = (self.calls.told().up_since, html.find("<main ")) else { return };
        let Some(at) = html[main..].find('>').map(|end| main + end + 1) else { return };
        let ran = window::now().unwrap_or(since).saturating_sub(since);
        html.insert_str(at, &format!(
            "<style>.oncall{{grid-column:1/-1;max-width:none;flex:none;display:flex;justify-content:flex-start;align-items:center;gap:12px;margin:0 0 8px;padding:6px 0;border-bottom:1px solid var(--bad);color:var(--bad);font-weight:700;font-variant-numeric:tabular-nums}}main[data-page=chat]>.oncall{{padding-inline:12px}}main:not([data-page=chat])>.oncall{{position:sticky;top:var(--bar);z-index:4;background:var(--bg)}}.oncall button{{padding:6px 14px;font:inherit;color:var(--bad);background:none;border:1px solid;border-radius:8px}}</style>\
             <p class=\"oncall\" data-since=\"{since}\" data-key=\"{}\">On the line <b>{}:{:02}</b> <button type=\"button\">End call</button></p>\
             <img src=\"data:,\" alt=\"\" hidden onerror=\"import('/console_call.js').then(m=>m.line())\">",
            crate::render::esc(&self.write_token), ran / 60, ran % 60,
        ));
    }

    /// Count a page a signed-in person opened (crate::page_opens). A count that cannot be kept never fails the page.
    fn count_open(&self, page: &str, request: &HttpRequest) {
        let keep = self.settings.page_opens_days;
        let Some(now) = UtcTimestamp::now().filter(|_| keep > 0 && crate::page_opens::is_open(request)) else { return };
        self.metrics.note_page_open(page, now.unix_parts().0 as f64);
        let phone = request.header("user-agent").is_some_and(|u| u.contains("Mobi"));
        let zone = crate::render::display_zone(&self.settings);
        if let Err(why) = crate::page_opens::note(&self.page_opens_path(), page, phone, now.unix_parts().0, &zone, keep) {
            eprintln!("console: a page open was not counted: {why}");
        }
    }

    fn read_part(&self, page: &Page, part: &str) -> PageData {
        if page.key == "signing" && part == "receipts" {
            return self.store.read_signing_receipts();
        }
        // The page's own read, so a fold says what the page above it counted.
        self.read_data(page, "", &Map::new())
    }

    /// The last exchanges of the agent whose private lane is open, from its own transcript (crate::sensors::lane_said),
    /// with the sealing `sensors::Scope` gives it. Only for a reader who may write to that
    /// agent. Its words are the agent's own session, so the caller reaches this only on a draw that passed the gate.
    fn add_exchanges(&self, facts: &mut Map<String, Value>) {
        let Some(room) = facts.get_mut("room").and_then(Value::as_object_mut) else { return };
        let Some(seat) = room.get("seat").and_then(Value::as_str).map(str::to_owned) else { return };
        room.insert("said".into(), self.store.lane_said(&seat));
    }

    /// The agents in Chat's list as he looks for them, each with its newest answer. Only on a draw for a reader who is
    /// signed in: the answers are the agents' own sessions, so they go on this draw and never into the held page.
    pub(super) fn add_agents(&self, facts: &mut Map<String, Value>, by: &Eyes) {
        if facts.get("dms") != Some(&Value::Bool(true)) { return; }
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(self.held_seats().as_ref())) else { return };
        chat.his_agents(facts, &agents, &self.store.global_dir(), self.settings.chat_rooms_shown, by);
        // An agent's own session holds what the owner types there: another person reads its answers in his lane.
        if !by.whose.is_owner() { return; }
        let Some(rooms) = facts.get_mut("rooms").and_then(Value::as_array_mut) else { return };
        let ask = rooms.iter().filter(|r| r["seat"].is_string()).map(|r| serde_json::json!({"seat": r["seat"], "state": "listed"})).collect();
        let mut read = PageData::ready(Vec::new(), Map::from_iter([("records".to_owned(), Value::Array(ask))]));
        self.store.enrich_said(&mut read, None, true);
        let said = read.facts.get("records").and_then(Value::as_array).into_iter().flatten();
        for (room, one) in rooms.iter_mut().filter(|r| r["seat"].is_string()).zip(said) { room["said"] = one["said"].clone(); }
    }

    /// Every agent that has a record here and has not left; None when there is none.
    fn agents_here(&self, held: Option<&Held>) -> Option<Vec<crate::sensors::Agent>> {
        let mut agents = self.store.agents()?;
        let records = held.and_then(|h| h.facts.get("records")).and_then(Value::as_array);
        let gone: std::collections::BTreeSet<&str> = records.into_iter().flatten()
            .filter(|r| matches!(r["state"].as_str(), Some("Archived" | "Gone" | "Retired" | fleetd_seats::state::NOT_STARTED))).filter_map(|r| r["seat"].as_str()).collect();
        agents.retain(|a| !gone.contains(a.seat.as_str()));
        (!agents.is_empty()).then_some(agents)
    }

    /// Home's agents, each with what it last said has changed and what it said to him: first those he has not answered, the
    /// newest first, then in the order Chat lists them. Only on a draw for a reader who is signed in, and never in the held
    /// page: the words are the agents' own sessions. `to` is the one whose row the address opens.
    fn going(&self, to: &str, hand: crate::look_seats::Hand<'_>) -> Vec<crate::look_home::Going> {
        // Home's own read keeps the Agents page's fresh; a draw asks for no other.
        let held = self.cache.get("seats", f64::MAX).map(|(held, _)| held);
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(held.as_ref())) else { return Vec::new() };
        let global = self.store.global_dir();
        let first = chat.first_agents(&agents, &global, crate::home_work::AGENTS_READ);
        let nothing = PageData::ready(Vec::new(), Map::new());
        let mut rows = crate::pages_people_trace::going_of(held.as_deref().unwrap_or(&nothing), &first, &self.board_cache.held().map(|board| crate::live::free_places(&board)).unwrap_or_default(), |seats| self.store.statuses(seats), &crate::render::display_zone(&self.settings), &global, hand);
        let wrote = chat.wrote_last(&agents);
        for row in &mut rows {
            let Some(oldest) = row.said.last() else { continue };
            row.wrote = chat.wrote_at(&row.seat, &wrote, oldest.at);
            if row.seat == to { row.open = Some(if hand.can_dm { crate::look_seats::write_box(to, hand) } else { String::new() }); }
        }
        rows.sort_by(|a, b| b.waits().total_cmp(&a.waits()));
        rows
    }

    /// The read the Agents page holds. One past its time is used, and refilled behind the draw.
    fn held_seats(&self) -> Option<Held> {
        match self.cache.lookup("seats", self.settings.seats_ttl_s) {
            crate::cache::CacheLookup::Fresh(held, _) => Some(held),
            crate::cache::CacheLookup::Stale { data, claim, .. } => {
                if let (Some(claim), Some(page)) = (claim, page_by_key("seats")) {
                    self.spawn_background_fill(page, "seats".to_owned(), claim, String::new(), Map::new());
                }
                Some(data)
            }
            crate::cache::CacheLookup::Miss => None,
        }
    }

    /// Who is up, of every agent (pages_people_trace::agents_of), by Home's own rule (home_work::is_up), from the read the
    /// Agents page holds: with none held the room says nothing of it.
    fn count_presence(&self, facts: &mut Map<String, Value>) {
        let Some(presence) = facts.get_mut("room").and_then(|r| r.get_mut("presence")).filter(|p| p.is_object()) else { return };
        let Some(held) = self.held_seats() else { return };
        let Some(records) = held.facts.get("records").and_then(Value::as_array) else { return };
        let (global, now) = (self.store.global_dir(), crate::home_work::now_s() as f64);
        let here: Vec<&Value> = crate::pages_people_trace::agents_of(records).collect();
        let up: Vec<&str> = here.iter().filter(|r| crate::home_work::is_up(&global, r, now)).filter_map(|r| r["seat"].as_str()).collect();
        *presence = serde_json::json!({"up": up, "of": here.len()});
    }

    /// What the room's speakers do now, from the read the Agents page holds: never a read of its own, so a room is drawn as
    /// fast with it. One past its time is used and refilled behind the draw, as every held page is.
    fn add_doing(&self, facts: &mut Map<String, Value>) {
        let Some(room) = facts.get_mut("room").filter(|r| r.is_object()) else { return };
        let speakers = crate::chat::speakers(room);
        if speakers.is_empty() { return; }
        let Some(held) = self.held_seats() else {
            room["doing_note"] = Value::from("not read yet; the Agents page has it");
            return;
        };
        let tasks = crate::home_work::task_rows(self.tasks.as_ref());
        room["doing"] = crate::pages_people_trace::doing_of(&held, &speakers, &tasks, &crate::render::display_zone(&self.settings));
    }
}

/// Where a page that another page took in went, with the words of its address the new page still reads.
fn moved_to(key: &str, query: &Map<String, Value>) -> Option<String> {
    let word = |k: &str| query.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (path, kept): (&str, &[&str]) = match key {
        "roster" | "team" => ("/seats", &["group", "state", "project", "q", "seat", "all"]),
        "quota" => ("/capacity", &["accounts_page", "history_page"]),
        "plan" => ("/work", &["page"]),
        // Pages that are gone: the old address leads to where the thing is read now.
        "utilization" | "progress" => ("/activity", &[]),
        // The machines are read on /nodes; the menu has always said Machines.
        "machines" => ("/nodes", &[]),
        // No land writes a check of its own any more; what landed and how main took it is on the Land record.
        "nodes" if word("tab") == Some("land") => ("/landed", &[]),
        // What landed is listed once, on the Land record.
        "signing" if word("tab") == Some("landed") => ("/landed", &[]),
        _ => return None,
    };
    let kept: Vec<String> = kept.iter().filter_map(|k| Some(format!("{k}={}", crate::pages_b2::qenc(word(k)?)))).collect();
    let mut params: Vec<String> = match key {
        "team" if ["group", "state", "q", "seat", "all"].iter().all(|k| word(k).is_none()) => vec!["tab=team".into()],
        "team" if word("group").is_none() => vec!["group=project".into()],
        "plan" => vec!["tab=take".into()],
        "utilization" => vec!["by=lanes".into()],
        "quota" if !kept.is_empty() => vec!["tab=accounts".into()],
        _ => Vec::new(),
    };
    params.extend(kept);
    Some(if params.is_empty() { path.to_owned() } else { format!("{path}?{}", params.join("&")) })
}

fn page_cache_key(page: &Page, arg: &str, query: &Map<String, Value>) -> String {
    if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) {
        return "seats".to_owned();
    }
    if page.key == "activity" {
        return "activity".to_owned();
    }
    if page.key == "chat" {
        let mut parts = vec![arg.to_owned()];
        for name in ["dms", "tab", "q", "unread", "all", "last", "full", "tome", "thread", "his"] {
            match query.get(name).and_then(Value::as_str) {
                Some(v) if !v.is_empty() => parts.push(format!("{name}={v}")),
                _ => {}
            }
        }
        return format!("chat:{}", parts.join("&"));
    }
    if page.key == "map" {
        return crate::map_page::cache_key(query);
    }
    // Every tab and list page of Signing draws from one reading (a named record is never held: `signing_fresh`).
    if page.key == "signing" {
        return "signing".to_owned();
    }
    if arg.is_empty() {
        page.key.to_owned()
    } else {
        format!("{}:{arg}", page.key)
    }
}

struct SlowDraw { page: &'static str, view: String, began: Instant, cpu: Option<std::time::Duration>, laps: Vec<(&'static str, u128)> }
impl SlowDraw {
    fn lap(&mut self, part: &'static str) { self.laps.push((part, self.began.elapsed().as_millis())); }
}
impl Drop for SlowDraw {
    fn drop(&mut self) {
        let ms = self.began.elapsed().as_millis();
        if ms <= 200 { return; }
        // Little CPU beside a long wall is a wait, for a lock or a processor.
        let cpu = self.cpu.zip(fleetd_infra::time::thread_cpu()).map(|(a, b)| b.saturating_sub(a).as_millis());
        eprintln!("console: a draw of {}{} took {ms} ms, CPU ms {cpu:?}, ms at the end of each: {:?}", self.page, self.view, self.laps);
    }
}
