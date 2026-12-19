//! `DataSource` backed by the user's real Instagram account through `net`. Real ids, users and image
//! URLs are mapped onto the mock types the screens already render: users get stable small ids in a
//! growing table (index 0 is you), images get URL-backed seeds (`images::url_seed`).
//!
//! Account actions (like, save, comment, follow, DMs, seen marks) are real Instagram mutations; the
//! ids they need are kept in the registry as content loads.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};

use mock::{Aspect, Message, MessageBody, Post, Story, Thread, User};
use net::api::{self, Client};

use crate::{
    data::{ActivityItem, CollectionKey, CommentData, DataSource, GifItem, HighlightData, ProfileData, ProfileForm, SavedCollection, SearchHits, Suggestion},
    images::{image_seed, url_seed},
};

/// Instagram ids of one inbox thread.
#[derive(Clone, Default)]
struct ThreadIds {
    fbid: String,
    viewer_fbid: String,
    /// `thread_id`, for mark-as-read.
    thread_id: String,
    /// Newest message id seen (mark-as-read takes it).
    newest: String,
    /// The other person, for 1:1 threads.
    one_to_one: Option<u64>,
}

#[derive(Default)]
struct Registry {
    users: Vec<User>,
    by_username: HashMap<String, u64>,
    threads: HashMap<u64, ThreadIds>,
    /// Lumen user id → Instagram numeric user id, needed to open a profile.
    pks: HashMap<u64, String>,
    /// Lumen post id → Instagram media pk, needed for comments and actions.
    media: HashMap<u64, String>,
    /// A chat's `thread_id` (what typing events name) → Lumen thread id.
    ig_threads: HashMap<String, u64>,
    /// Messaging id (what activity status names) → Lumen user id.
    fbids: HashMap<String, u64>,
    /// Lumen post id → shortcode, for the post's link.
    codes: HashMap<u64, String>,
    /// Lumen message id → attachment id (forwarding photos / videos).
    attachments: HashMap<u64, String>,
    /// Lumen message id → shared post's media id (forwarding shares).
    shares: HashMap<u64, String>,
    reels_cursor: Option<String>,
    explore_cursor: Option<String>,
    /// Lumen message id → Instagram message id (reactions).
    msgs: HashMap<u64, String>,
    /// (story user, segment) → (reel id, frame), for the seen mutation.
    frames: HashMap<(u64, usize), (String, api::Post)>,
    /// Where the feed continues; `None` once Instagram says there's no more.
    feed_cursor: Option<String>,
    /// After the timeline ends the feed keeps going with Explore posts, like Instagram's suggested
    /// posts: `None` not started, `Some(cursor)` going, `Some(None)` Explore ran out too.
    feed_recs: Option<Option<String>>,
    /// Posts already in the feed, so suggestions never repeat one.
    feed_seen: std::collections::HashSet<u64>,
    /// Instagram user id → (fetched at, note and music preview). Notes change rarely; the inbox refreshes every 20 s.
    notes: HashMap<String, (std::time::Instant, Option<(String, Option<String>)>)>,
}

impl Registry {
    /// `user`, also remembering their numeric id when known.
    fn user_pk(&mut self, username: &str, name: &str, avatar_url: &str, pk: &str) -> u64 {
        let id = self.user(username, name, avatar_url);
        if !pk.is_empty() {
            self.pks.insert(id, pk.to_owned());
        }
        id
    }

    fn user_ref(&mut self, u: &api::UserRef) -> u64 {
        let id = self.user_pk(&u.username, &u.full_name, &u.avatar_url, &u.pk);
        self.users[id as usize].verified |= u.is_verified;
        if u.you_follow.is_some() {
            self.users[id as usize].you_follow = u.you_follow;
        }
        id
    }

    fn user(&mut self, username: &str, name: &str, avatar_url: &str) -> u64 {
        if let Some(&id) = self.by_username.get(username) {
            let u = &mut self.users[id as usize];
            if !avatar_url.is_empty() {
                u.avatar_seed = url_seed(avatar_url);
            }
            return id;
        }
        let id = self.users.len() as u64;
        self.users.push(User {
            id,
            name: if name.is_empty() { username.to_owned() } else { name.to_owned() },
            username: username.to_owned(),
            avatar_seed: if avatar_url.is_empty() { hash(username) & !(1 << 63) } else { url_seed(avatar_url) },
            hue: (hash(username) % 360) as f32 / 360.0,
            verified: false,
            you_follow: None,
        });
        self.by_username.insert(username.to_owned(), id);
        id
    }
}

pub struct InstagramDataSource {
    client: Arc<Client>,
    reg: Mutex<Registry>,
}

impl InstagramDataSource {
    pub fn new(client: Arc<Client>) -> Self {
        let mut reg = Registry::default();
        // Index 0 is always the viewer; the real username fills in once tokens load.
        reg.user("you", "You", "");
        InstagramDataSource { client, reg: Mutex::new(reg) }
    }

    fn me(&self) {
        let Ok(t) = self.client.tokens() else { return };
        let Some(name) = t.username else { return };
        let mut reg = self.reg.lock().unwrap();
        if let Some(pk) = &t.user_pk {
            reg.pks.insert(0, pk.clone());
        }
        if reg.users[0].username == "you" {
            reg.by_username.remove("you");
            reg.users[0].username = name.clone();
            reg.users[0].name = name.clone();
            reg.by_username.insert(name, 0);
            if let Some(url) = &t.avatar_url {
                reg.users[0].avatar_seed = url_seed(url);
            }
        }
    }

    fn post(&self, p: &api::Post) -> Option<Post> {
        let img = p.image.as_ref()?;
        let user = {
            let mut reg = self.reg.lock().unwrap();
            reg.media.insert(hash(&p.id), p.pk.clone());
            if !p.code.is_empty() {
                reg.codes.insert(hash(&p.id), p.code.clone());
            }
            let user = reg.user_pk(&p.username, "", &p.avatar_url, &p.user_id);
            reg.users[user as usize].verified = p.is_verified;
            user
        };
        Some(Post {
            id: hash(&p.id),
            user,
            image_seed: image_seed(img),
            aspect: Aspect::Exact(img.width as f32 / img.height.max(1) as f32),
            caption: p.caption.clone(),
            likes: p.like_count.min(u32::MAX as u64) as u32,
            liked: p.has_liked,
            comments: p.comment_count.min(u32::MAX as u64) as u32,
            reposts: p.repost_count.min(u32::MAX as u64) as u32,
            shares: p.share_count.min(u32::MAX as u64) as u32,
            posted_at: p.taken_at,
            slides: p.slides.iter().skip(1).map(image_seed).collect(),
            video: p.video_url.clone(),
        })
    }

    pub fn thread_from(&self, t: &api::InboxThread) -> Thread {
        let mut reg = self.reg.lock().unwrap();
        // A 1:1 thread's title is the other person's name; a group's is the group's (handled by the caller).
        let name = |u: &str| if t.is_group || t.title.is_empty() { u.to_owned() } else { t.title.clone() };
        let at = |v: &Vec<String>, i: usize| v.get(i).cloned().unwrap_or_default();
        let members: Vec<u64> = t.usernames.iter().enumerate().map(|(i, u)| reg.user_pk(u, &name(u), &at(&t.avatar_urls, i), &at(&t.user_ids, i))).collect();
        let other = members.first().copied().unwrap_or(0);
        let id = hash(&t.id);
        let ids = ThreadIds {
            fbid: t.id.clone(),
            viewer_fbid: t.viewer_fbid.clone(),
            thread_id: reg.threads.get(&id).map(|x| x.thread_id.clone()).unwrap_or_default(),
            newest: t.last_message.as_ref().map(|m| m.id.clone()).unwrap_or_default(),
            one_to_one: (!t.is_group && t.usernames.len() == 1).then_some(other),
        };
        reg.threads.insert(id, ids);
        if !t.thread_id.is_empty() {
            reg.ig_threads.insert(t.thread_id.clone(), id);
        }
        for (u, fbid) in members.iter().zip(&t.user_fbids).filter(|(_, f)| !f.is_empty()) {
            reg.fbids.insert(fbid.clone(), *u);
        }
        let last_from_me = t.last_message.as_ref().is_some_and(|m| m.sender_fbid == t.viewer_fbid);
        let nicknames = members.iter().zip(&t.nicknames).filter(|(_, n)| !n.is_empty()).map(|(u, n)| (*u, n.clone())).chain((!t.viewer_nickname.is_empty()).then(|| (0, t.viewer_nickname.clone()))).collect();
        Thread {
            id,
            user: other,
            members,
            title: (t.is_group && !t.title.is_empty()).then(|| t.title.clone()),
            last_from_me,
            seen_at: Some(t.seen_by_others_ms / 1000),
            preview: match (&t.reaction_preview, &t.last_message) {
                (Some(r), _) => r.clone(),
                (None, Some(m)) => {
                    // Instagram's own snippet when it sends one, else worded by kind like its rows.
                    let what = || match () {
                        _ if last_from_me => format!("You sent {}", api::sent_what(m)),
                        _ if t.is_group && !m.sender_username.is_empty() => format!("{} sent {}", m.sender_username, api::sent_what(m)),
                        _ => format!("Sent {}", api::sent_what(m)),
                    };
                    let text = m.text.clone().or_else(|| m.admin.clone()).unwrap_or_else(|| if m.snippet.is_empty() { what() } else { m.snippet.clone() });
                    // Like Instagram: "You: hi", and in groups "name: hi".
                    if last_from_me && m.text.is_some() {
                        format!("You: {text}")
                    } else if t.is_group && m.text.is_some() && !m.sender_username.is_empty() {
                        format!("{}: {text}", m.sender_username)
                    } else {
                        text
                    }
                }
                (None, None) => String::new(),
            },
            last_at: t.last_activity_ms / 1000,
            unread: t.unread,
            message_count: 0,
            muted: t.muted,
            active_ago: None,
            unread_count: t.unread as u32,
            note: None,
            note_audio: None,
            pinned: t.pinned,
            read_at: (t.viewer_read_ms > 0).then(|| t.viewer_read_ms / 1000),
            icon: (t.is_group && !t.image_url.is_empty()).then(|| crate::images::url_seed(&t.image_url)),
            nicknames,
        }
    }

    /// `other`: who to credit when a message carries no sender details (the 1:1 partner).
    pub fn messages_from(&self, thread: u64, other: u64, viewer_fbid: &str, msgs: &[api::DirectMessage]) -> Vec<Message> {
        // Log lines aren't bubbles, and neither is an entry with nothing to show (Instagram's own
        // chat skips those too; they used to read "Sent an attachment").
        let empty = |m: &api::DirectMessage| {
            m.text.is_none() && m.media.is_none() && m.audio_ms.is_none() && m.share.is_none() && m.call.is_none() && m.admin.is_none() && m.view_once.is_none() && m.snippet.is_empty()
        };
        let msgs: Vec<&api::DirectMessage> = msgs.iter().filter(|m| !m.log && !empty(m)).collect();
        {
            let mut reg = self.reg.lock().unwrap();
            reg.msgs.extend(msgs.iter().map(|m| (msg_id(&m.id), m.id.clone())));
            if let (Some(t), Some(m)) = (reg.threads.get_mut(&thread), msgs.iter().max_by_key(|m| m.timestamp_ms)) {
                t.newest = m.id.clone();
            }
        }
        let mut reg = self.reg.lock().unwrap();
        // Messaging id → user, from the senders of these messages (reactions only carry the id).
        let mut by_fbid: HashMap<String, u64> = HashMap::from([(viewer_fbid.to_owned(), 0)]);
        for m in &msgs {
            if !m.sender_username.is_empty() && m.sender_fbid != viewer_fbid {
                let u = reg.user_pk(&m.sender_username, "", &m.sender_avatar, &m.sender_id);
                by_fbid.insert(m.sender_fbid.clone(), u);
            }
        }
        let mut out: Vec<Message> = msgs
            .iter()
            .map(|m| {
                let from_me = m.sender_fbid == viewer_fbid;
                let sender = match () {
                    _ if from_me => 0,
                    _ if m.sender_username.is_empty() => other,
                    _ => reg.user_pk(&m.sender_username, "", &m.sender_avatar, &m.sender_id),
                };
                let aspect = |w: u32, h: u32| if w > 0 && h > 0 { mock::Aspect::Exact(w as f32 / h as f32) } else { mock::Aspect::Square };
                let body = match (&m.media, m.audio_ms, &m.text) {
                    _ if m.admin.is_some() => MessageBody::Event(m.admin.clone().unwrap_or_default()),
                    _ if m.view_once.is_some() => MessageBody::ViewOnce { replayable: m.view_once == Some(true) },
                    // "You started a video chat", "Audio call ended", "Missed audio call"…
                    _ if m.call.is_some() => {
                        let t = m.call.as_deref().unwrap_or_default().to_lowercase();
                        MessageBody::Call { video: t.contains("video"), ended: t.contains("ended"), missed: t.contains("missed") }
                    }
                    _ if m.share.is_some() => {
                        let x = m.share.clone().unwrap_or_default();
                        MessageBody::Share {
                            seed: (!x.preview_url.is_empty()).then(|| url_seed(&x.preview_url)),
                            aspect: aspect(x.width, x.height),
                            title: x.title,
                            text: x.text,
                            avatar: (!x.author_avatar.is_empty()).then(|| url_seed(&x.author_avatar)),
                            reel: x.decoration == "REEL",
                            media_id: x.target_id,
                        }
                    }
                    (Some(x), _, _) if m.sticker || x.animated.is_some() => MessageBody::Sticker { seed: url_seed(&x.url), aspect: aspect(x.width, x.height), anim: x.animated.clone() },
                    (Some(x), _, _) if x.video => MessageBody::Video { seed: url_seed(&x.url), aspect: aspect(x.width, x.height), url: x.video_url.clone() },
                    (Some(x), _, _) => MessageBody::Image { seed: url_seed(&x.url), aspect: aspect(x.width, x.height) },
                    (None, Some(ms), _) => MessageBody::Voice { ms, url: m.audio_url.clone() },
                    (None, None, Some(text)) => MessageBody::Text(text.clone()),
                    _ => MessageBody::Notice(if m.snippet.is_empty() { "Sent an attachment".into() } else { m.snippet.clone() }),
                };
                Message {
                    id: msg_id(&m.id),
                    thread,
                    from_me,
                    sender,
                    sent_at: m.timestamp_ms / 1000,
                    body,
                    reactions: m.reactions.iter().filter_map(|(r, _)| r.chars().next()).collect(),
                    reactors: m.reactions.iter().filter(|(r, _)| !r.is_empty()).map(|(_, who)| by_fbid.get(who).copied().unwrap_or(other)).collect(),
                    nickname: Some(m.sender_name.clone()).filter(|n| !n.is_empty() && !from_me),
                    reply: m.reply.as_ref().map(|(fbid, name, text)| (if fbid == viewer_fbid { "you".to_owned() } else { name.clone() }, text.clone())),
                    reply_id: m.reply_id.as_deref().map(msg_id),
                    quote: m.quote.as_ref().map(|(line, url)| (line.clone(), (!url.is_empty()).then(|| url_seed(url)))),
                }
            })
            .collect();
        for m in &msgs {
            if let Some(f) = m.media.as_ref().map(|x| x.fbid.clone()).filter(|f| !f.is_empty()) {
                reg.attachments.insert(msg_id(&m.id), f);
            }
            if let Some(t) = m.share.as_ref().map(|x| x.target_id.clone()).filter(|t| !t.is_empty()) {
                reg.shares.insert(msg_id(&m.id), t);
            }
        }
        drop(reg);
        out.sort_by_key(|m| m.sent_at);
        out
    }

    /// Instagram's id and your fbid for a Lumen thread id (from the last inbox load).
    pub fn thread_ids(&self, thread: u64) -> Option<(String, String)> {
        self.reg.lock().unwrap().threads.get(&thread).map(|t| (t.fbid.clone(), t.viewer_fbid.clone()))
    }

    fn media_pk(&self, post: &Post) -> Result<String, String> {
        self.reg.lock().unwrap().media.get(&post.id).cloned().ok_or_else(|| "post not loaded from Instagram".to_owned())
    }

    fn user_pk_of(&self, user: u64) -> Result<String, String> {
        self.reg.lock().unwrap().pks.get(&user).cloned().ok_or_else(|| "unknown Instagram user".to_owned())
    }

    fn thread(&self, thread: u64) -> Result<ThreadIds, String> {
        self.reg.lock().unwrap().threads.get(&thread).cloned().ok_or_else(|| "thread not loaded from Instagram".to_owned())
    }

    /// Register a list of people; logs and returns nothing on failure.
    /// One page of the inbox (the first when `after` is `None`) and the next page's cursor.
    fn inbox_page(&self, after: Option<&str>) -> (Vec<Thread>, Option<String>) {
        self.me();
        match self.client.inbox_raw_after(after) {
            Ok(v) => {
                if after.is_none() {
                    save_cache("inbox", &v);
                }
                // No per-person note fetches: the notes tray (one query) already has them, and ~36
                // note queries per inbox load counted toward Instagram's rate limit.
                self.threads_from_raw(&v, false)
            }
            Err(e) => {
                eprintln!("[live] inbox: {e}");
                (Vec::new(), None)
            }
        }
    }

    /// Threads of a raw inbox page; `notes` fetches the 1:1 partners' notes (network).
    fn threads_from_raw(&self, v: &serde_json::Value, notes: bool) -> (Vec<Thread>, Option<String>) {
        let page = api::parse_inbox(v);
        let next = page.next_cursor;
        let inbox = page.items;
        let mut threads: Vec<Thread> = inbox.iter().map(|t| self.thread_from(t)).collect();
        if notes {
            // 1:1 partners' notes, refetched at most every 5 minutes each.
            let partners: Vec<String> = inbox.iter().filter(|t| !t.is_group).filter_map(|t| t.user_ids.first().cloned()).filter(|id| !id.is_empty()).collect();
            let notes = self.notes(&partners);
            for (t, raw) in threads.iter_mut().zip(&inbox) {
                if !raw.is_group
                    && let Some((text, audio)) = raw.user_ids.first().and_then(|id| notes.get(id).cloned().flatten())
                {
                    t.note = Some(text);
                    t.note_audio = audio;
                }
            }
        }
        let mut reg = self.reg.lock().unwrap();
        for (fbid, tid) in api::parse_thread_ids(v) {
            if let Some(x) = reg.threads.get_mut(&hash(&fbid)) {
                x.thread_id = tid;
            }
        }
        (threads, next)
    }

    fn people(&self, what: &str, r: Result<Vec<api::UserRef>, String>) -> Vec<u64> {
        let rows = r.unwrap_or_else(|e| {
            eprintln!("[live] {what}: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        rows.iter().map(|u| reg.user_ref(u)).collect()
    }

    /// Notes of these people (Instagram user ids), from the cache when fresher than 5 minutes;
    /// stale ones are fetched in parallel. A failed fetch counts as "no note" until the next refresh.
    fn notes(&self, ids: &[String]) -> HashMap<String, Option<(String, Option<String>)>> {
        const FRESH: std::time::Duration = std::time::Duration::from_secs(300);
        let stale: Vec<String> = {
            let reg = self.reg.lock().unwrap();
            ids.iter().filter(|id| reg.notes.get(*id).is_none_or(|(at, _)| at.elapsed() > FRESH)).cloned().collect()
        };
        let fetched: Vec<(String, Option<(String, Option<String>)>)> = std::thread::scope(|s| {
            let jobs: Vec<_> = stale.iter().map(|id| s.spawn(move || (id.clone(), self.client.note_with_audio(id).unwrap_or_else(|e| {
                eprintln!("[live] note: {e}");
                None
            })))).collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        let mut reg = self.reg.lock().unwrap();
        let now = std::time::Instant::now();
        for (id, note) in fetched {
            reg.notes.insert(id, (now, note));
        }
        ids.iter().map(|id| (id.clone(), reg.notes.get(id).and_then(|(_, n)| n.clone()))).collect()
    }

    fn posts_or_log(&self, what: &str, r: Result<Vec<api::Post>, String>) -> Vec<Post> {
        match r {
            Ok(p) => p.iter().filter_map(|p| self.post(p)).collect(),
            Err(e) => {
                eprintln!("[live] {what}: {e}");
                Vec::new()
            }
        }
    }

    fn feed_page(&self, cursor: Option<&str>) -> Result<Vec<Post>, String> {
        let raw = self.client.feed_raw(cursor)?;
        let page = api::parse_feed(&raw);
        self.reg.lock().unwrap().feed_cursor = page.next_cursor.clone();
        let posts: Vec<Post> = page.items.iter().filter_map(|p| self.post(p)).collect();
        let mut reg = self.reg.lock().unwrap();
        if cursor.is_none() {
            // A fresh first page (a refresh) replaces whatever was shown, so nothing in it is a repeat.
            reg.feed_seen.clear();
            reg.feed_recs = None;
        }
        let posts = calm(posts);
        Ok(posts.into_iter().filter(|p| reg.feed_seen.insert(p.id)).collect())
    }

    fn feed_more_once(&self) -> Vec<Post> {
        let (cursor, recs) = {
            let reg = self.reg.lock().unwrap();
            (reg.feed_cursor.clone(), reg.feed_recs.clone())
        };
        if let Some(cursor) = cursor {
            return self.feed_page(Some(&cursor)).unwrap_or_else(|e| {
                eprintln!("[live] feed more: {e}");
                Vec::new()
            });
        }
        // Caught up: suggested posts from Explore, endlessly (until Explore itself ends). A calm
        // feed stops here instead.
        if crate::settings::calm_feed() {
            self.reg.lock().unwrap().feed_recs = Some(None);
            return Vec::new();
        }
        let after = match recs {
            Some(None) => return Vec::new(),
            Some(Some(c)) => Some(c),
            None => None,
        };
        match self.client.explore(after.as_deref()) {
            Ok(p) => {
                self.reg.lock().unwrap().feed_recs = Some(p.next_cursor.clone());
                let posts: Vec<Post> = p.items.iter().filter_map(|x| self.post(x)).collect();
                let mut reg = self.reg.lock().unwrap();
                posts.into_iter().filter(|p| reg.feed_seen.insert(p.id)).collect()
            }
            Err(e) => {
                eprintln!("[live] feed suggestions: {e}");
                Vec::new()
            }
        }
    }
}

impl DataSource for InstagramDataSource {
    fn reconnect(&self) {
        let _ = self.client.ping();
    }

    fn log_in(&self) {
        self.client.net().show_login();
    }

    fn activity(&self) -> Vec<ActivityItem> {
        let rows = self.client.activity().unwrap_or_else(|e| {
            eprintln!("[live] activity: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        rows.iter()
            .map(|a| ActivityItem {
                user: if a.username.is_empty() { 0 } else { reg.user_pk(&a.username, "", &a.avatar_url, &a.user_id) },
                text: a.text.clone(),
                at: a.timestamp,
                thumb: a.thumbnail_url.as_deref().map(url_seed),
                following: a.following,
                post: a.media_id.clone(),
                story: a.story.clone(),
            })
            .collect()
    }

    fn profile(&self, user: u64) -> Option<ProfileData> {
        if user == 0 {
            self.me();
        }
        let (pk, username) = {
            let reg = self.reg.lock().unwrap();
            (reg.pks.get(&user).cloned()?, reg.users.get(user as usize)?.username.clone())
        };
        let p = self.client.profile(&pk).map_err(|e| eprintln!("[live] profile: {e}")).ok()?;
        {
            // The profile has the full name and the large photo; update the table.
            let mut reg = self.reg.lock().unwrap();
            let u = &mut reg.users[user as usize];
            u.verified = p.is_verified;
            if !p.full_name.is_empty() {
                u.name = p.full_name.clone();
            }
            if !p.avatar_url.is_empty() {
                u.avatar_seed = url_seed(&p.avatar_url);
            }
        }
        let locked = p.is_private && !p.you_follow && user != 0;
        let (grid, grid_next) = if locked {
            (Vec::new(), None)
        } else {
            match self.client.user_posts(&username, None) {
                Ok(page) => (page.items.iter().filter_map(|x| self.post(x)).collect(), page.next_cursor),
                Err(e) => {
                    eprintln!("[live] posts: {e}");
                    (Vec::new(), None)
                }
            }
        };
        let highlights = if locked {
            Vec::new()
        } else {
            self.client.highlights(&pk).unwrap_or_default().into_iter().map(|h| HighlightData { cover: url_seed(&h.cover_url), key: h.id, title: h.title }).collect()
        };
        Some(ProfileData {
            bio: p.biography,
            posts: p.posts,
            followers: p.followers,
            following: p.following,
            is_private: p.is_private,
            verified: p.is_verified,
            you_follow: p.you_follow,
            requested: p.requested,
            grid,
            grid_next,
            highlights,
        })
    }

    fn comments(&self, post: &Post) -> Vec<CommentData> {
        let Some(pk) = self.reg.lock().unwrap().media.get(&post.id).cloned() else { return Vec::new() };
        let rows = self.client.comments(&pk).unwrap_or_else(|e| {
            eprintln!("[live] comments: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        rows.iter()
            .map(|c| CommentData { key: c.id.clone(), user: reg.user_pk(&c.username, "", &c.avatar_url, &c.user_id), text: c.text.clone(), at: c.created_at, likes: c.likes, replies: c.replies, gif: c.gif.as_ref().map(|(u, w, h)| (u.clone(), *w as f32 / (*h).max(1) as f32)) })
            .collect()
    }

    fn replies(&self, post: &Post, comment: &CommentData) -> Vec<CommentData> {
        let Some(pk) = self.reg.lock().unwrap().media.get(&post.id).cloned() else { return Vec::new() };
        let rows = self.client.replies(&pk, &comment.key).unwrap_or_else(|e| {
            eprintln!("[live] replies: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        rows.iter()
            .map(|c| CommentData { key: c.id.clone(), user: reg.user_pk(&c.username, "", &c.avatar_url, &c.user_id), text: c.text.clone(), at: c.created_at, likes: c.likes, replies: 0, gif: c.gif.as_ref().map(|(u, w, h)| (u.clone(), *w as f32 / (*h).max(1) as f32)) })
            .collect()
    }

    fn highlight_frames(&self, key: &str) -> Vec<(u64, Option<String>)> {
        self.client.highlight_frames(key).map(|f| f.iter().filter_map(|p| Some((image_seed(p.image.as_ref()?), p.video_url.clone()))).collect()).unwrap_or_else(|e| {
            eprintln!("[live] highlight: {e}");
            Vec::new()
        })
    }

    fn suggested(&self, count: u32) -> Vec<Suggestion> {
        self.me();
        let rows = self.client.suggested(count).unwrap_or_else(|e| {
            eprintln!("[live] suggested: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        rows.iter()
            .map(|s| Suggestion {
                user: reg.user_pk(&s.username, &s.full_name, &s.avatar_url, &s.user_id),
                context: s.context.clone(),
                facepile: s.facepile_urls.iter().filter(|u| !u.is_empty()).map(|u| url_seed(u)).collect(),
            })
            .collect()
    }

    fn users(&self) -> Vec<User> {
        self.reg.lock().unwrap().users.clone()
    }

    fn threads(&self) -> Vec<Thread> {
        self.threads_page().0
    }

    fn threads_page(&self) -> (Vec<Thread>, Option<String>) {
        self.inbox_page(None)
    }

    fn more_threads(&self, cursor: &str) -> (Vec<Thread>, Option<String>) {
        self.inbox_page(Some(cursor))
    }

    fn messages(&self, thread: &Thread) -> Vec<Message> {
        self.messages_page(thread).0
    }

    fn messages_page(&self, thread: &Thread) -> (Vec<Message>, Option<String>) {
        let Some((fbid, viewer)) = self.thread_ids(thread.id) else { return (Vec::new(), None) };
        match self.client.messages_page(&fbid, None) {
            Ok((m, next)) => (self.messages_from(thread.id, thread.user, &viewer, &m), next),
            Err(e) => {
                eprintln!("[live] messages: {e}");
                (Vec::new(), None)
            }
        }
    }

    fn older_messages(&self, thread: &Thread, cursor: &str) -> (Vec<Message>, Option<String>) {
        let Some((fbid, viewer)) = self.thread_ids(thread.id) else { return (Vec::new(), None) };
        match self.client.messages_page(&fbid, Some(cursor)) {
            Ok((m, next)) => {
                // An older page must not move the "newest message" read receipts point at.
                let newest = self.reg.lock().unwrap().threads.get(&thread.id).map(|t| t.newest.clone());
                let out = self.messages_from(thread.id, thread.user, &viewer, &m);
                if let Some(n) = newest
                    && let Some(t) = self.reg.lock().unwrap().threads.get_mut(&thread.id)
                {
                    t.newest = n;
                }
                (out, next)
            }
            Err(e) => {
                eprintln!("[live] older messages: {e}");
                // Keep the cursor so scrolling up tries again.
                (Vec::new(), Some(cursor.to_owned()))
            }
        }
    }

    fn feed(&self) -> Vec<Post> {
        self.me();
        // One page up front so the first posts show as soon as it lands; the feed's paging row
        // asks `feed_more` for the next page from the stored cursor as you scroll.
        {
            let mut reg = self.reg.lock().unwrap();
            reg.feed_cursor = None;
            reg.feed_recs = None;
            reg.feed_seen.clear();
        }
        self.feed_page(None).unwrap_or_else(|e| {
            eprintln!("[live] feed: {e}");
            Vec::new()
        })
    }

    fn cached_threads(&self) -> Vec<Thread> {
        load_cache("inbox").map(|v| self.threads_from_raw(&v, false).0).unwrap_or_default()
    }

    fn feed_more(&self) -> Vec<Post> {
        // A page of only repeats would read as "the end": try a few more pages first.
        for _ in 0..3 {
            let posts = self.feed_more_once();
            let done = { let reg = self.reg.lock().unwrap(); reg.feed_cursor.is_none() && reg.feed_recs == Some(None) };
            if !posts.is_empty() || done {
                return posts;
            }
        }
        Vec::new()
    }


    fn likers(&self, post: &Post) -> Vec<u64> {
        self.people("likers", self.media_pk(post).and_then(|pk| self.client.likers(&pk)))
    }

    fn followers(&self, user: u64) -> Vec<u64> {
        self.people("followers", self.user_pk_of(user).and_then(|pk| self.client.follow_list(&pk, true)))
    }

    fn following(&self, user: u64) -> Vec<u64> {
        self.people("following", self.user_pk_of(user).and_then(|pk| self.client.follow_list(&pk, false)))
    }

    fn follow_page(&self, user: u64, followers: bool, query: &str, cursor: Option<&str>) -> (Vec<u64>, Option<String>) {
        match self.user_pk_of(user).and_then(|pk| self.client.follow_page(&pk, followers, query, cursor)) {
            Ok(page) => {
                let mut reg = self.reg.lock().unwrap();
                (page.items.iter().map(|u| reg.user_ref(u)).collect(), page.next_cursor)
            }
            Err(e) => {
                eprintln!("[live] follow list: {e}");
                (Vec::new(), None)
            }
        }
    }

    fn call_start(&self, thread: &Thread, video: bool) -> Result<(), String> {
        let (fbid, _) = self.thread_ids(thread.id).ok_or("chat not loaded from Instagram")?;
        self.client.net().call_start(&fbid, video);
        Ok(())
    }

    fn my_comments(&self) -> Vec<(Post, String, String)> {
        let rows = self.client.my_comments().unwrap_or_else(|e| {
            eprintln!("[live] my comments: {e}");
            Vec::new()
        });
        rows.iter().filter_map(|c| Some((self.post(&c.post)?, c.text.clone(), c.ago.clone()))).collect()
    }

    fn typing_match(&self, thread: &str, sender: &str) -> Option<(u64, u64)> {
        let reg = self.reg.lock().unwrap();
        let t = *reg.ig_threads.get(thread)?;
        let u = reg.pks.iter().find(|(_, pk)| pk.as_str() == sender).map(|(u, _)| *u)?;
        Some((t, u))
    }

    fn user_by_fbid(&self, fbid: &str) -> Option<u64> {
        self.reg.lock().unwrap().fbids.get(fbid).copied()
    }

    fn send_typing(&self, thread: &Thread, on: bool) {
        // Instagram's web composer only sends typing in 1:1 chats.
        let ids = self.reg.lock().unwrap().threads.get(&thread.id).filter(|i| i.one_to_one.is_some()).map(|i| i.fbid.clone());
        if let Some(fbid) = ids {
            self.client.net().typing(&fbid, on);
        }
    }

    fn call_cmd(&self, cmd: &str) {
        self.client.net().call_cmd(cmd);
    }

    fn call_close(&self) {
        self.client.net().call_close();
    }

    fn call_answer(&self, join: bool) {
        self.client.net().call_answer(join);
    }

    fn post_note(&self, text: &str) -> Result<(), String> {
        self.client.create_note(text)
    }

    fn delete_note(&self) -> Result<(), String> {
        self.client.delete_my_note(&self.user_pk_of(0)?)
    }

    fn follow_requests(&self) -> Vec<u64> {
        match self.client.follow_requests() {
            Ok(list) => {
                let mut reg = self.reg.lock().unwrap();
                list.iter().map(|u| reg.user_ref(u)).collect()
            }
            Err(e) => {
                eprintln!("[live] follow requests: {e}");
                Vec::new()
            }
        }
    }

    fn answer_follow_request(&self, user: u64, approve: bool) -> Result<(), String> {
        self.client.answer_follow_request(&self.user_pk_of(user)?, approve)
    }

    fn search_users(&self, query: &str) -> Vec<u64> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        self.people("search", self.client.search_users(q))
    }

    fn my_note(&self) -> Option<String> {
        self.me();
        let pk = self.reg.lock().unwrap().pks.get(&0).cloned()?;
        self.notes(&[pk.clone()]).remove(&pk).flatten().map(|(text, _)| text)
    }

    fn notes_tray(&self) -> Vec<(u64, String, Option<String>)> {
        self.me();
        let rows = self.client.notes_tray().unwrap_or_else(|e| {
            eprintln!("[live] notes tray: {e}");
            Vec::new()
        });
        let mut reg = self.reg.lock().unwrap();
        // Yours (user 0) included: Messages takes its song from here and shows the rest.
        rows.iter().map(|(u, text, audio)| (reg.user_ref(u), text.clone(), audio.clone())).collect()
    }

    fn thread_for_user(&self, user: u64) -> Option<u64> {
        self.reg.lock().unwrap().threads.iter().find(|(_, t)| t.one_to_one == Some(user)).map(|(&id, _)| id)
    }

    fn thread_for_fbid(&self, fbid: &str) -> Option<u64> {
        self.reg.lock().unwrap().threads.iter().find(|(_, t)| t.fbid == fbid).map(|(&id, _)| id)
    }

    fn set_like(&self, post: &Post, on: bool) -> Result<(), String> {
        self.client.set_like(&self.media_pk(post)?, on)
    }

    fn set_saved(&self, post: &Post, on: bool) -> Result<(), String> {
        self.client.set_saved(&self.media_pk(post)?, on)
    }

    fn add_comment(&self, post: &Post, text: &str, reply_to: Option<&str>) -> Result<CommentData, String> {
        let c = self.client.add_comment(&self.media_pk(post)?, text, reply_to.filter(|k| !k.is_empty()))?;
        let user = if c.username.is_empty() { 0 } else { self.reg.lock().unwrap().user_pk(&c.username, "", &c.avatar_url, &c.user_id) };
        let gif = c.gif.map(|(u, w, h)| (u, w as f32 / h.max(1) as f32));
        Ok(CommentData { key: c.id, user, text: c.text, at: c.created_at, likes: 0, replies: 0, gif })
    }

    fn set_follow(&self, user: u64, on: bool) -> Result<bool, String> {
        self.client.set_follow(&self.user_pk_of(user)?, on)
    }

    fn send_message(&self, thread: &Thread, text: &str) -> Result<(), String> {
        // A new chat (no thread on Instagram yet): address the person; the thread appears on send.
        let id = match self.thread(thread.id) {
            Ok(t) => self.client.send_text(&t.fbid, text)?,
            Err(_) => {
                let pks: Vec<String> = thread.members.iter().map(|&u| self.user_pk_of(u)).collect::<Result<_, _>>()?;
                self.client.send_text_to(None, &pks.iter().map(String::as_str).collect::<Vec<_>>(), text, None)?
            }
        };
        if let Some(t) = self.reg.lock().unwrap().threads.get_mut(&thread.id).filter(|_| !id.is_empty()) {
            t.newest = id;
        }
        Ok(())
    }

    fn react_message(&self, thread: &Thread, message: &Message, emoji: char, on: bool) -> Result<(), String> {
        let t = self.thread(thread.id)?;
        let mid = self.reg.lock().unwrap().msgs.get(&message.id).cloned().ok_or("message not loaded from Instagram")?;
        self.client.react(&t.fbid, &mid, &emoji.to_string(), on)
    }

    fn mark_thread_read(&self, thread: &Thread) {
        let Ok(t) = self.thread(thread.id) else { return };
        if t.newest.is_empty() || t.thread_id.is_empty() {
            return;
        }
        if let Err(e) = self.client.mark_thread_read(&t.thread_id, &t.newest) {
            eprintln!("[live] mark read: {e}");
        }
    }

    fn send_reply(&self, thread: &Thread, text: &str, reply_to: &Message) -> Result<(), String> {
        let t = self.thread(thread.id)?;
        let mid = self.reg.lock().unwrap().msgs.get(&reply_to.id).cloned();
        let id = self.client.send_text_to(Some(&t.fbid), &[], text, mid.as_deref())?;
        if let Some(t) = self.reg.lock().unwrap().threads.get_mut(&thread.id).filter(|_| !id.is_empty()) {
            t.newest = id;
        }
        Ok(())
    }

    fn accept_request(&self, thread: &Thread) -> Result<(), String> {
        self.client.accept_request(&self.thread(thread.id)?.fbid)
    }

    fn requests(&self) -> Vec<Thread> {
        match self.client.requests() {
            Ok(p) => p.items.iter().map(|t| self.thread_from(t)).collect(),
            Err(e) => {
                eprintln!("[live] requests: {e}");
                Vec::new()
            }
        }
    }

    fn set_comment_like(&self, _post: &Post, comment: &CommentData, on: bool) -> Result<(), String> {
        if comment.key.is_empty() {
            return Err("comment not confirmed yet".into());
        }
        self.client.set_comment_like(&comment.key, on)
    }

    fn delete_comment(&self, post: &Post, comment: &CommentData) -> Result<(), String> {
        if comment.key.is_empty() {
            return Err("comment not confirmed yet".into());
        }
        self.client.delete_comment(&self.media_pk(post)?, &comment.key)
    }

    fn set_story_like(&self, story: &Story, segment: usize, on: bool) -> Result<(), String> {
        let (_, frame) = self.reg.lock().unwrap().frames.get(&(story.user, segment)).cloned().ok_or("story frame not loaded from Instagram")?;
        self.client.set_story_like(&frame.pk, on)
    }

    fn story_reply(&self, story: &Story, segment: usize, text: &str) -> Result<(), String> {
        let (reel, frame) = self.reg.lock().unwrap().frames.get(&(story.user, segment)).cloned().ok_or("story frame not loaded from Instagram")?;
        let owner = self.user_pk_of(story.user)?;
        let thread = self.thread_for_user(story.user).and_then(|id| self.thread(id).ok()).map(|t| t.fbid);
        self.client.story_reply(&frame.pk, &reel, text, thread.as_deref(), &owner)
    }

    fn search(&self, query: &str) -> SearchHits {
        let r = self.client.search_all(query).unwrap_or_else(|e| {
            eprintln!("[live] search: {e}");
            Default::default()
        });
        let mut reg = self.reg.lock().unwrap();
        SearchHits { users: r.users.iter().map(|u| reg.user_ref(u)).collect(), hashtags: r.hashtags, places: r.places }
    }

    fn collection(&self, key: &CollectionKey) -> Vec<Post> {
        let r = match key {
            CollectionKey::Hashtag(tag) => self.client.keyword_posts(&format!("#{tag}")),
            CollectionKey::Place { id, .. } => self.client.location_posts(id),
            CollectionKey::Liked => self.client.liked(),
            CollectionKey::Commented => return self.my_comments().into_iter().map(|(p, ..)| p).collect(),
        };
        self.posts_or_log("collection", r)
    }

    fn gifs(&self, query: &str, stickers: bool) -> Vec<GifItem> {
        match self.client.gifs(query, stickers) {
            Ok(g) => g.into_iter().map(|g| GifItem { id: g.id, still: (!g.webp_url.is_empty()).then(|| g.webp_url.clone()), url: g.mp4_url, width: g.width, height: g.height }).collect(),
            Err(e) => {
                eprintln!("[live] gifs: {e}");
                Vec::new()
            }
        }
    }

    fn send_gif(&self, thread: &Thread, gif: &GifItem, sticker: bool) -> Result<(), String> {
        let t = self.thread(thread.id).map_err(|_| "Send a text message first to start this chat".to_owned())?;
        self.client.send_gif(&t.fbid, &gif.id, sticker)
    }

    fn send_photo(&self, thread: &Thread, bytes: &[u8], filename: &str, mime: &str) -> Result<(), String> {
        let t = self.thread(thread.id).map_err(|_| "Send a text message first to start this chat".to_owned())?;
        let id = self.client.upload_attachment(bytes, filename, mime, None)?;
        self.client.send_attachment(&t.fbid, &id, None).map(drop)
    }

    fn send_voice(&self, thread: &Thread, m4a: &[u8], amplitudes: &[f32]) -> Result<(), String> {
        let t = self.thread(thread.id).map_err(|_| "Send a text message first to start this chat".to_owned())?;
        let id = self.client.upload_attachment(m4a, "voice.m4a", "audio/mp4", Some((amplitudes.to_vec(), net::capture::WAVE_RATE)))?;
        self.client.send_attachment(&t.fbid, &id, None).map(drop)
    }

    fn story_of(&self, user: u64) -> Option<Story> {
        let pk = self.user_pk_of(user).ok()?;
        let f = self.client.story_reel(&pk).map_err(|e| eprintln!("[live] story: {e}")).ok().filter(|f| !f.is_empty())?;
        let mut reg = self.reg.lock().unwrap();
        let shown: Vec<&api::Post> = f.iter().filter(|p| p.image.is_some()).collect();
        // Keyed by the shown index: the viewer's segment numbers skip frames without an image.
        for (i, p) in shown.iter().enumerate() {
            reg.frames.insert((user, i), (pk.clone(), (*p).clone()));
        }
        Some(Story {
            user,
            seen: false,
            segments: shown.iter().filter_map(|p| p.image.as_ref()).map(image_seed).collect(),
            videos: shown.iter().map(|p| p.video_url.clone()).collect(),
            liked: shown.iter().map(|p| p.has_liked).collect(),
        })
    }

    fn reels(&self, more: bool) -> Vec<Post> {
        let after = if more { self.reg.lock().unwrap().reels_cursor.clone() } else { None };
        if more && after.is_none() {
            return Vec::new();
        }
        match self.client.reels(after.as_deref()) {
            Ok(p) => {
                self.reg.lock().unwrap().reels_cursor = p.next_cursor.clone();
                p.items.iter().filter_map(|x| self.post(x)).collect()
            }
            Err(e) => {
                eprintln!("[live] reels: {e}");
                Vec::new()
            }
        }
    }

    fn explore(&self, more: bool) -> Vec<Post> {
        let after = if more { self.reg.lock().unwrap().explore_cursor.clone() } else { None };
        if more && after.is_none() {
            return Vec::new();
        }
        match self.client.explore(after.as_deref()) {
            Ok(p) => {
                self.reg.lock().unwrap().explore_cursor = p.next_cursor.clone();
                p.items.iter().filter_map(|x| self.post(x)).collect()
            }
            Err(e) => {
                eprintln!("[live] explore: {e}");
                Vec::new()
            }
        }
    }

    fn saved(&self, collection: Option<&str>) -> Vec<Post> {
        self.posts_or_log("saved", self.client.saved(collection))
    }

    fn collections(&self) -> Vec<SavedCollection> {
        match self.client.collections() {
            Ok(c) => c.into_iter().map(|(id, name, cover)| SavedCollection { id, name, cover: cover.as_ref().map(image_seed) }).collect(),
            Err(e) => {
                eprintln!("[live] collections: {e}");
                Vec::new()
            }
        }
    }

    fn archive_days(&self) -> Result<Vec<String>, String> {
        // shortcut: newest 120 days only; page further if anyone has a longer archive to browse.
        self.client.story_archive_days(120)
    }

    fn archive_day(&self, day: &str) -> Vec<crate::data::ArchivedStory> {
        let posts = self.client.story_reel(day).unwrap_or_else(|e| {
            eprintln!("[live] archive day: {e}");
            Vec::new()
        });
        posts.iter().filter_map(|p| Some(crate::data::ArchivedStory { id: p.id.clone(), image: image_seed(p.image.as_ref()?), at: p.taken_at, video: p.video_url.clone() })).collect()
    }

    fn story_frames(&self, reel: &str) -> Option<(u64, Vec<crate::data::ArchivedStory>)> {
        let posts = self.client.story_reel(reel).map_err(|e| eprintln!("[live] story frames: {e}")).ok().filter(|p| !p.is_empty())?;
        // Archive days are always yours, and their frames don't name an owner.
        let owner = match &posts[0] {
            _ if reel.starts_with("archiveDay:") => 0,
            // No owner on the frames: a live reel's id is its owner's id.
            p if p.username.is_empty() => self.reg.lock().unwrap().pks.iter().find(|(_, pk)| pk.as_str() == reel).map_or(0, |(u, _)| *u),
            p => self.reg.lock().unwrap().user_pk(&p.username, "", &p.avatar_url, &p.user_id),
        };
        let frames = posts.iter().filter_map(|p| Some(crate::data::ArchivedStory { id: p.id.clone(), image: image_seed(p.image.as_ref()?), at: p.taken_at, video: p.video_url.clone() })).collect();
        Some((owner, frames))
    }

    fn create_highlight(&self, title: &str, media_ids: &[String]) -> Result<(), String> {
        self.client.create_highlight(title, media_ids)
    }

    fn profile_form(&self) -> Option<ProfileForm> {
        let form = self.client.profile_form().map_err(|e| eprintln!("[live] profile form: {e}")).ok()?;
        let me = self.profile(0)?;
        let text = |k: &str| form[k].as_str().map(str::to_owned).or_else(|| form[k].as_i64().map(|n| n.to_string()));
        // Everything Instagram sent besides what the dialog edits goes back unchanged.
        let keep = ["email", "phone_number", "gender", "custom_gender", "chaining_enabled"]
            .iter()
            .filter_map(|k| Some((k.to_string(), match &form[*k] { serde_json::Value::Bool(b) => if *b { "on".into() } else { String::new() }, _ => text(k)? })))
            .collect();
        Some(ProfileForm {
            name: text("first_name").unwrap_or_else(|| self.reg.lock().unwrap().users[0].name.clone()),
            username: text("username").unwrap_or_else(|| self.reg.lock().unwrap().users[0].username.clone()),
            bio: text("biography").unwrap_or_else(|| me.bio.clone()),
            website: text("external_url").unwrap_or_default(),
            keep,
        })
    }

    fn save_profile(&self, f: &ProfileForm) -> Result<(), String> {
        let mut fields: Vec<(&str, &str)> = vec![("first_name", &f.name), ("username", &f.username), ("biography", &f.bio), ("external_url", &f.website)];
        fields.extend(f.keep.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        self.client.save_profile(&fields)
    }

    fn pin_thread(&self, thread: &Thread, on: bool) -> Result<(), String> {
        self.client.pin_thread(&self.thread(thread.id)?.fbid, on)
    }

    fn mute_thread(&self, thread: &Thread, on: bool) -> Result<(), String> {
        self.client.mute_thread(&self.thread(thread.id)?.fbid, on)
    }

    fn delete_thread(&self, thread: &Thread) -> Result<(), String> {
        self.client.delete_thread(&self.thread(thread.id)?.fbid)
    }

    fn edit_message(&self, thread: &Thread, message: &Message, text: &str) -> Result<(), String> {
        let t = self.thread(thread.id)?;
        let mid = self.reg.lock().unwrap().msgs.get(&message.id).cloned().ok_or("message not loaded from Instagram")?;
        self.client.edit_message(&t.fbid, &mid, text)
    }

    fn unsend(&self, thread: &Thread, message: &Message) -> Result<(), String> {
        let t = self.thread(thread.id)?;
        let mid = self.reg.lock().unwrap().msgs.get(&message.id).cloned().ok_or("message not loaded from Instagram")?;
        let tid = if t.thread_id.is_empty() { t.fbid.clone() } else { t.thread_id.clone() };
        self.client.unsend(&tid, &mid)
    }

    fn forward(&self, from: &Thread, message: &Message, to: &Thread) -> Result<(), String> {
        let to_ids = self.thread(to.id).map_err(|_| "Open that chat once, then forward to it".to_owned())?;
        let (att, share) = {
            let reg = self.reg.lock().unwrap();
            (reg.attachments.get(&message.id).cloned(), reg.shares.get(&message.id).cloned())
        };
        match (&message.body, att, share) {
            (MessageBody::Text(text), _, _) => self.client.send_text(&to_ids.fbid, text).map(drop),
            (_, _, Some(media_id)) => self.client.share_media(&media_id, Some(&to_ids.fbid), ""),
            (_, Some(fbid), _) => self.client.forward_media(&to_ids.fbid, &fbid, &self.thread(from.id)?.fbid),
            _ => Err("This kind of message can't be forwarded from taqueria yet".into()),
        }
    }

    fn set_repost(&self, post: &Post, on: bool) -> Result<(), String> {
        self.client.set_repost(&self.media_pk(post)?, on)
    }

    fn share_post(&self, post: &Post, thread: &Thread) -> Result<(), String> {
        let pk = self.media_pk(post)?;
        match self.thread(thread.id) {
            Ok(t) => self.client.share_media(&pk, Some(&t.fbid), ""),
            Err(_) => self.client.share_media(&pk, None, &self.user_pk_of(thread.user)?),
        }
    }

    fn post_link(&self, post: &Post) -> Option<String> {
        self.reg.lock().unwrap().codes.get(&post.id).map(|c| format!("https://www.instagram.com/p/{c}/"))
    }

    fn media_post(&self, media_id: &str) -> Option<Post> {
        let p = self.client.media(media_id).map_err(|e| eprintln!("[live] media: {e}")).ok()?;
        self.post(&p)
    }

    fn full_post(&self, post: &Post) -> Option<Post> {
        let pk = self.reg.lock().unwrap().media.get(&post.id).cloned()?;
        self.media_post(&pk)
    }

    fn grid_page(&self, user: u64, tab: usize, cursor: Option<&str>) -> (Vec<Post>, Option<String>) {
        let page = match tab {
            0 => self.reg.lock().unwrap().users.get(user as usize).map(|u| u.username.clone()).ok_or_else(|| "unknown user".to_owned()).and_then(|name| self.client.user_posts(&name, cursor)),
            2 => self.user_pk_of(user).and_then(|pk| self.client.reposts_page(&pk, cursor)),
            3 => self.user_pk_of(user).and_then(|pk| self.client.tagged_page(&pk, cursor)),
            _ => return (Vec::new(), None),
        };
        match page {
            Ok(p) => (p.items.iter().filter_map(|x| self.post(x)).collect(), p.next_cursor),
            Err(e) => {
                eprintln!("[live] grid page: {e}");
                (Vec::new(), None)
            }
        }
    }

    fn mark_story_seen(&self, story: &Story, segment: usize) {
        let Some((reel, frame)) = self.reg.lock().unwrap().frames.get(&(story.user, segment)).cloned() else { return };
        if let Err(e) = self.client.mark_story_seen(&reel, &frame) {
            eprintln!("[live] story seen: {e}");
        }
    }

    fn stories(&self) -> Vec<Story> {
        // Runs alongside feed(): make sure "you" is named before the tray registers your own reel.
        self.me();
        let tray = match self.client.story_tray() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[live] stories: {e}");
                return Vec::new();
            }
        };
        // One request per person, in parallel (the bridge runs them concurrently in the page).
        let frames: HashMap<String, Vec<api::Post>> = std::thread::scope(|sc| {
            let jobs: Vec<_> = tray.iter().map(|r| (r.id.clone(), sc.spawn(|| self.client.story_reel(&r.id)))).collect();
            jobs.into_iter()
                .filter_map(|(id, j)| match j.join() {
                    Ok(Ok(f)) => Some((id, f)),
                    Ok(Err(e)) => {
                        eprintln!("[live] story frames: {e}");
                        None
                    }
                    Err(_) => None,
                })
                .collect()
        });
        let mut reg = self.reg.lock().unwrap();
        tray.iter()
            .map(|r| {
                // A user's reel id is their numeric id.
                let user = reg.user_pk(&r.username, "", &r.avatar_url, &r.id);
                // Without frames, show the avatar so the viewer still opens.
                let (segments, videos, liked) = match frames.get(&r.id).filter(|f| !f.is_empty()) {
                    Some(f) => {
                        let shown: Vec<&api::Post> = f.iter().filter(|p| p.image.is_some()).collect();
                        // Keyed by the shown index: the viewer's segment numbers skip frames without an image.
                        for (i, p) in shown.iter().enumerate() {
                            reg.frames.insert((user, i), (r.id.clone(), (*p).clone()));
                        }
                        (
                            shown.iter().filter_map(|p| p.image.as_ref()).map(image_seed).collect(),
                            shown.iter().map(|p| p.video_url.clone()).collect(),
                            shown.iter().map(|p| p.has_liked).collect(),
                        )
                    }
                    None => (vec![reg.users[user as usize].avatar_seed], Vec::new(), Vec::new()),
                };
                Story { user, seen: r.seen, segments, videos, liked }
            })
            .collect()
    }
}

fn hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Message ids stay at or below `u64::MAX / 2`: the Messages view keeps ids above that for your
/// unsent bubbles, and would re-append any server message hashed up there on every poll.
fn msg_id(s: &str) -> u64 {
    hash(s) >> 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_never_look_like_unsent_bubbles() {
        assert!((0..10_000).all(|i| msg_id(&format!("mid.$cAAA{i}")) <= u64::MAX / 2));
    }

    #[test]
    fn registry_ids_are_stable() {
        let mut r = Registry::default();
        let a = r.user("alice", "Alice A", "");
        let b = r.user("bob", "", "");
        assert_eq!((a, b, r.user("alice", "", "")), (0, 1, 0));
        assert_eq!(r.users[1].name, "bob");
    }
}

/// `<cache>\<account>-<what>.json`: the last first page of the feed / inbox, so they show
/// instantly at launch. Per account, removed when you log out of it.
fn cache_path(account: &str, what: &str) -> Option<std::path::PathBuf> {
    Some(crate::settings::cache_dir().join(format!("{account}-{what}.json")))
}

fn save_cache(what: &str, v: &serde_json::Value) {
    let Some(p) = cache_path(&crate::settings::account(), what) else { return };
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    // Write then rename, so a crash mid-write never leaves a half file to parse next launch.
    let tmp = p.with_extension("tmp");
    if serde_json::to_vec(v).ok().is_some_and(|b| std::fs::write(&tmp, b).is_ok()) {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn load_cache(what: &str) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(cache_path(&crate::settings::account(), what)?).ok()?).ok()
}

/// Forget an account's cached feed and inbox (logging out).
pub fn drop_cache(account: &str) {
    // "feed": older versions cached it too.
    for what in ["feed", "inbox"] {
        if let Some(p) = cache_path(account, what) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Calm feed (Settings): photos only, no reels or videos.
fn calm(posts: Vec<Post>) -> Vec<Post> {
    if crate::settings::calm_feed() { posts.into_iter().filter(|p| p.video.is_none()).collect() } else { posts }
}
