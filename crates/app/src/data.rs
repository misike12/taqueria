//! The seam between the screens and their data: `live::InstagramDataSource`.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui_kit::{App, Global};
use mock::{Message, Post, Story, Thread, User};

/// Blocking data access. Always called on a background thread.
pub trait DataSource: Send + Sync + 'static {
    fn users(&self) -> Vec<User>;
    fn threads(&self) -> Vec<Thread>;
    /// The first page of chats and the cursor of the next one (`None`: that's all of them).
    fn threads_page(&self) -> (Vec<Thread>, Option<String>) {
        (self.threads(), None)
    }
    /// The chats after `cursor`, and the next cursor.
    fn more_threads(&self, _cursor: &str) -> (Vec<Thread>, Option<String>) {
        (Vec::new(), None)
    }
    fn messages(&self, thread: &Thread) -> Vec<Message>;
    /// The newest messages and the cursor of the older page (`None`: that's the whole chat).
    fn messages_page(&self, thread: &Thread) -> (Vec<Message>, Option<String>) {
        (self.messages(thread), None)
    }
    /// The page older than `cursor`, and the next cursor.
    fn older_messages(&self, _thread: &Thread, _cursor: &str) -> (Vec<Message>, Option<String>) {
        (Vec::new(), None)
    }
    fn feed(&self) -> Vec<Post>;
    /// The first inbox page as saved at the last launch.
    fn cached_threads(&self) -> Vec<Thread> {
        Vec::new()
    }
    fn stories(&self) -> Vec<Story>;
    /// Calls. Start rings the other side.
    fn call_start(&self, _thread: &Thread, _video: bool) -> Result<(), String> {
        Err("Calls need your Instagram account".into())
    }
    /// "mute", "unmute", "deafen", "undeafen" or "end".
    fn call_cmd(&self, _cmd: &str) {}
    /// Close the call page once the call is over (frees its memory).
    fn call_close(&self) {}
    /// Join or decline the incoming call.
    fn call_answer(&self, _join: bool) {}
    /// Post your note (replacing the current one) / delete it.
    fn post_note(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn delete_note(&self) -> Result<(), String> {
        Ok(())
    }
    /// People asking to follow you.
    fn follow_requests(&self) -> Vec<u64> {
        Vec::new()
    }
    /// Confirm or delete a follow request.
    fn answer_follow_request(&self, _user: u64, _approve: bool) -> Result<(), String> {
        Ok(())
    }
    /// Notifications, newest first.
    fn activity(&self) -> Vec<ActivityItem> {
        Vec::new()
    }
    /// "Suggested for you".
    fn suggested(&self, _count: u32) -> Vec<Suggestion> {
        Vec::new()
    }
    /// A profile; `user` 0 is you. `None` if it can't be loaded.
    fn profile(&self, user: u64) -> Option<ProfileData>;
    /// Frames (image seeds) of a highlight, by `HighlightData::key`.
    /// A highlight's frames: image and, for video frames, the file.
    fn highlight_frames(&self, key: &str) -> Vec<(u64, Option<String>)>;
    /// Comments under a post, oldest first as Instagram lists them.
    fn comments(&self, post: &Post) -> Vec<CommentData>;
    /// Your current note, for the notes tray.
    fn my_note(&self) -> Option<String> {
        None
    }
    /// Everyone else's notes above the inbox: (user, note, music preview url).
    fn notes_tray(&self) -> Vec<(u64, String, Option<String>)> {
        Vec::new()
    }
    /// Replies under one comment ("View replies (n)").
    fn replies(&self, _post: &Post, _comment: &CommentData) -> Vec<CommentData> {
        Vec::new()
    }

    // ---- Paging and lookups (defaults: nothing more). Always called on a background thread.
    /// The next feed page after what `feed` / earlier `feed_more` calls returned; empty when done.
    fn feed_more(&self) -> Vec<Post> {
        Vec::new()
    }
    /// People who liked a post ("Liked by" list).
    fn likers(&self, _post: &Post) -> Vec<u64> {
        Vec::new()
    }
    fn followers(&self, _user: u64) -> Vec<u64> {
        Vec::new()
    }
    fn following(&self, _user: u64) -> Vec<u64> {
        Vec::new()
    }
    /// One page of `user`'s followers (or who they follow), narrowed to `query` when it isn't
    /// empty, and the cursor for the next page (`None` at the end).
    fn follow_page(&self, user: u64, followers: bool, _query: &str, cursor: Option<&str>) -> (Vec<u64>, Option<String>) {
        if cursor.is_some() {
            return (Vec::new(), None);
        }
        (if followers { self.followers(user) } else { self.following(user) }, None)
    }
    /// Users matching a search, best first.
    fn search_users(&self, _query: &str) -> Vec<u64> {
        Vec::new()
    }
    /// The 1:1 conversation with `user`, if one exists.
    fn thread_for_user(&self, _user: u64) -> Option<u64> {
        None
    }
    /// The 1:1 or group conversation behind an Instagram thread fbid.
    fn thread_for_fbid(&self, _fbid: &str) -> Option<u64> {
        None
    }
    /// People, hashtags and places for a search-box query.
    fn search(&self, query: &str) -> SearchHits {
        SearchHits { users: self.search_users(query), ..Default::default() }
    }
    /// Posts of a hashtag or place page.
    fn collection(&self, _key: &CollectionKey) -> Vec<Post> {
        Vec::new()
    }
    /// A profile tab's first page (`cursor` None) or next page: Posts (0), Reposts (2), Tagged (3).
    /// The cursor that comes back is for the page after (`None`: that's all).
    fn grid_page(&self, _user: u64, _tab: usize, _cursor: Option<&str>) -> (Vec<Post>, Option<String>) {
        (Vec::new(), None)
    }
    /// The "Requests" folder of Messages.
    fn requests(&self) -> Vec<Thread> {
        Vec::new()
    }

    // ---- Account actions. Real Instagram requests in live mode. The UI applies them
    // optimistically through `Overrides` and reverts + toasts on `Err`.
    fn set_like(&self, _post: &Post, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_saved(&self, _post: &Post, _on: bool) -> Result<(), String> {
        Ok(())
    }
    /// `reply_to`: the comment (`CommentData::key`) this answers, if any.
    fn add_comment(&self, _post: &Post, text: &str, _reply_to: Option<&str>) -> Result<CommentData, String> {
        Ok(CommentData { key: String::new(), user: 0, text: text.to_owned(), at: mock::now(), likes: 0, replies: 0, gif: None })
    }
    /// `Ok(true)`: a follow request is pending (private account) rather than following.
    fn set_follow(&self, _user: u64, _on: bool) -> Result<bool, String> {
        Ok(false)
    }
    fn send_message(&self, _thread: &Thread, _text: &str) -> Result<(), String> {
        Ok(())
    }
    /// React with `emoji`, or (`on` false) take your reaction back.
    fn react_message(&self, _thread: &Thread, _message: &Message, _emoji: char, _on: bool) -> Result<(), String> {
        Ok(())
    }
    /// A post or reel by Instagram media id (shared in DMs).
    fn media_post(&self, _media_id: &str) -> Option<Post> {
        None
    }
    /// The whole post behind a thin grid tile (reposts carry no video, caption or date).
    fn full_post(&self, _post: &Post) -> Option<Post> {
        None
    }
    fn mark_thread_read(&self, _thread: &Thread) {}
    /// Send `text` as a reply to `reply_to` (swipe-to-reply).
    fn send_reply(&self, thread: &Thread, text: &str, _reply_to: &Message) -> Result<(), String> {
        self.send_message(thread, text)
    }
    fn accept_request(&self, _thread: &Thread) -> Result<(), String> {
        Ok(())
    }
    /// GIFs (or stickers) for the composer's picker.
    fn gifs(&self, _query: &str, _stickers: bool) -> Vec<GifItem> {
        Vec::new()
    }
    fn send_gif(&self, _thread: &Thread, _gif: &GifItem, _sticker: bool) -> Result<(), String> {
        Ok(())
    }
    /// Upload and send a photo or video file.
    fn send_photo(&self, _thread: &Thread, _bytes: &[u8], _filename: &str, _mime: &str) -> Result<(), String> {
        Ok(())
    }
    /// Upload and send a recorded voice note (M4A) with its waveform.
    fn send_voice(&self, _thread: &Thread, _m4a: &[u8], _amplitudes: &[f32]) -> Result<(), String> {
        Ok(())
    }
    /// Someone's current story, if they have one (profile avatar ring).
    fn story_of(&self, _user: u64) -> Option<Story> {
        None
    }
    /// Reels tab: first page, then (`more`) the next ones.
    fn reels(&self, _more: bool) -> Vec<Post> {
        Vec::new()
    }
    /// Explore grid: first page, then (`more`) the next ones.
    fn explore(&self, _more: bool) -> Vec<Post> {
        Vec::new()
    }
    /// Saved posts: all, or one collection.
    fn saved(&self, _collection: Option<&str>) -> Vec<Post> {
        Vec::new()
    }
    fn collections(&self) -> Vec<SavedCollection> {
        Vec::new()
    }
    /// Your archived story days, newest first.
    fn archive_days(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// A typing event's chat and person (from Instagram's `thread_id` and user pk), if both are known.
    fn typing_match(&self, _thread: &str, _sender: &str) -> Option<(u64, u64)> {
        None
    }
    /// The person behind a messaging id (activity status).
    fn user_by_fbid(&self, _fbid: &str) -> Option<u64> {
        None
    }
    /// Tell a chat you're typing (`on`) or stopped. 1:1 chats only, like Instagram's web app.
    fn send_typing(&self, _thread: &Thread, _on: bool) {}
    /// Your comments, newest first: (the post, your comment, Instagram's "17h").
    fn my_comments(&self) -> Vec<(Post, String, String)> {
        Vec::new()
    }
    /// One archive day's stories.
    fn archive_day(&self, _day: &str) -> Vec<ArchivedStory> {
        Vec::new()
    }
    /// A story reel (a user id or `archiveDay:…`): whose it is and its frames.
    fn story_frames(&self, _reel: &str) -> Option<(u64, Vec<ArchivedStory>)> {
        None
    }
    /// New highlight from archived stories (media ids; the first is the cover).
    fn create_highlight(&self, _title: &str, _media_ids: &[String]) -> Result<(), String> {
        Ok(())
    }
    /// Your profile's editable fields.
    fn profile_form(&self) -> Option<ProfileForm> {
        None
    }
    fn save_profile(&self, _form: &ProfileForm) -> Result<(), String> {
        Ok(())
    }
    fn pin_thread(&self, _thread: &Thread, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn mute_thread(&self, _thread: &Thread, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn delete_thread(&self, _thread: &Thread) -> Result<(), String> {
        Ok(())
    }
    fn edit_message(&self, _thread: &Thread, _message: &Message, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn unsend(&self, _thread: &Thread, _message: &Message) -> Result<(), String> {
        Ok(())
    }
    /// Send a message (text, photo, video or shared post) on to another chat.
    fn forward(&self, _from: &Thread, _message: &Message, _to: &Thread) -> Result<(), String> {
        Ok(())
    }
    fn set_repost(&self, _post: &Post, _on: bool) -> Result<(), String> {
        Ok(())
    }
    /// Send a post into a conversation.
    fn share_post(&self, _post: &Post, _thread: &Thread) -> Result<(), String> {
        Ok(())
    }
    /// The post's web address (Copy link).
    fn post_link(&self, _post: &Post) -> Option<String> {
        None
    }
    fn set_comment_like(&self, _post: &Post, _comment: &CommentData, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn delete_comment(&self, _post: &Post, _comment: &CommentData) -> Result<(), String> {
        Ok(())
    }
    fn set_story_like(&self, _story: &Story, _segment: usize, _on: bool) -> Result<(), String> {
        Ok(())
    }
    /// Reply to a story frame (it arrives in your DMs with them).
    fn story_reply(&self, _story: &Story, _segment: usize, _text: &str) -> Result<(), String> {
        Ok(())
    }
    /// Tell Instagram a story frame was viewed.
    fn mark_story_seen(&self, _story: &Story, _segment: usize) {}
    /// The offline banner's "Reconnect": one cheap request, which clears the banner if it succeeds.
    fn reconnect(&self) {}
    /// The logged-out banner's "Log in": Instagram's own login window.
    fn log_in(&self) {}
}

#[derive(Clone, Debug, PartialEq)]
pub struct SavedCollection {
    pub id: String,
    pub name: String,
    pub cover: Option<u64>,
}

/// One story from your archive.
#[derive(Clone, Debug)]
pub struct ArchivedStory {
    /// Instagram media id (`{pk}_{user}`), what a new highlight takes.
    pub id: String,
    pub image: u64,
    pub at: i64,
    pub video: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ProfileForm {
    pub name: String,
    pub username: String,
    pub bio: String,
    pub website: String,
    /// Fields Instagram expects back unchanged (email, phone, gender, …).
    pub keep: Vec<(String, String)>,
}

/// A GIF / sticker search result.
#[derive(Clone, Debug, PartialEq)]
pub struct GifItem {
    pub id: String,
    /// The MP4 (GIFs), for a first-frame thumbnail.
    pub url: String,
    /// A still-decodable image (stickers: animated WebP), drawn directly when present.
    pub still: Option<String>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default)]
pub struct SearchHits {
    pub users: Vec<u64>,
    /// (name without '#', subtitle)
    pub hashtags: Vec<(String, String)>,
    /// (location id, title, subtitle)
    pub places: Vec<(String, String, String)>,
}

/// A grid of posts opened from search, or your liked posts (More → Your activity).
#[derive(Clone, Debug, PartialEq)]
pub enum CollectionKey {
    Hashtag(String),
    Place { id: String, title: String },
    Liked,
    /// Your comments (More → Your activity → Comments).
    Commented,
}

impl CollectionKey {
    pub fn title(&self) -> String {
        match self {
            CollectionKey::Hashtag(t) => format!("#{t}"),
            CollectionKey::Place { title, .. } => title.clone(),
            CollectionKey::Liked | CollectionKey::Commented => "Your activity".into(),
        }
    }
}

/// Optimistic UI state layered over loaded data, shared by every screen so a follow, like, save or
/// viewed story shows the same everywhere at once.
#[derive(Default)]
pub struct Overrides {
    pub following: HashMap<u64, bool>,
    pub liked: HashMap<u64, bool>,
    pub saved: HashMap<u64, bool>,
    pub reposted: HashMap<u64, bool>,
    /// Follow requests you sent (private accounts) or cancelled this run.
    pub requested: HashMap<u64, bool>,
    /// Users whose story you've viewed this run (rings turn grey).
    pub seen_stories: HashSet<u64>,
}
impl Global for Overrides {}

pub fn overrides(cx: &App) -> &Overrides {
    cx.global::<Overrides>()
}

pub fn is_following(cx: &App, user: u64, loaded: bool) -> bool {
    overrides(cx).following.get(&user).copied().unwrap_or(loaded)
}

/// A follow request to `user` is pending.
pub fn is_requested(cx: &App, user: u64, loaded: bool) -> bool {
    overrides(cx).requested.get(&user).copied().unwrap_or(loaded)
}

pub fn is_liked(cx: &App, post: u64, loaded: bool) -> bool {
    overrides(cx).liked.get(&post).copied().unwrap_or(loaded)
}

pub fn is_saved(cx: &App, post: u64, loaded: bool) -> bool {
    overrides(cx).saved.get(&post).copied().unwrap_or(loaded)
}

pub fn story_seen(cx: &App, user: u64, loaded: bool) -> bool {
    loaded || overrides(cx).seen_stories.contains(&user)
}

/// Run an account action on a worker; on failure undo the optimistic change and say so in a toast.
pub fn act(
    cx: &mut App,
    what: &'static str,
    revert: impl FnOnce(&mut App) + 'static,
    f: impl FnOnce(&dyn DataSource) -> Result<(), String> + Send + 'static,
) {
    act_or_retry(cx, what, revert, f, None);
}

/// `act`, and the failure toast offers Retry, which runs `retry` (the whole action again).
fn act_or_retry(
    cx: &mut App,
    what: &'static str,
    revert: impl FnOnce(&mut App) + 'static,
    f: impl FnOnce(&dyn DataSource) -> Result<(), String> + Send + 'static,
    retry: Option<std::rc::Rc<dyn Fn(&mut App)>>,
) {
    let source = cx.global::<Data>().0.clone();
    cx.spawn(async move |cx| {
        let result = cx.background_executor().spawn(async move { f(&*source) }).await;
        if let Err(e) = result {
            eprintln!("[action] {what}: {e}");
            let _ = cx.update(|cx| {
                // Offline: keep it as done and send it once the connection is back.
                if let Some(r) = retry.as_ref().filter(|_| net::health::state() == net::health::Health::Offline) {
                    cx.default_global::<Offline>().0.push(r.clone());
                    return;
                }
                revert(cx);
                match retry {
                    Some(r) => crate::shell::toast_with(cx, format!("Couldn't {what}"), "Instagram didn't take it.", 3, "Retry", move |cx| r(cx)),
                    None => crate::shell::toast(cx, format!("Couldn't {what}"), "Try again in a moment.", 3),
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

/// Actions that failed while offline, re-run once the connection is back (`flush_offline`).
#[derive(Default)]
struct Offline(Vec<std::rc::Rc<dyn Fn(&mut App)>>);
impl Global for Offline {}

pub fn flush_offline(cx: &mut App) {
    for r in std::mem::take(&mut cx.default_global::<Offline>().0) {
        r(cx);
    }
}

pub fn set_following(cx: &mut App, user: u64, on: bool) {
    set_following_hint(cx, user, on, false);
}

/// Follow / unfollow. `private`: the account is private, so a follow becomes "Requested" at once
/// (their follower count doesn't move). Unfollowing also cancels a pending request.
pub fn set_following_hint(cx: &mut App, user: u64, on: bool, private: bool) {
    let o = overrides(cx);
    let (before_f, before_r) = (o.following.get(&user).copied(), o.requested.get(&user).copied());
    {
        let o = cx.global_mut::<Overrides>();
        if on && private {
            o.requested.insert(user, true);
        } else {
            o.following.insert(user, on);
            o.requested.insert(user, false);
        }
    }
    cx.refresh_windows();
    let source = cx.global::<Data>().0.clone();
    cx.spawn(async move |cx| {
        let result = cx.background_executor().spawn(async move { source.set_follow(user, on) }).await;
        let _ = cx.update(|cx| {
            let o = cx.global_mut::<Overrides>();
            match result {
                // Instagram made it a request: not following, count unchanged.
                Ok(true) => {
                    o.following.insert(user, false);
                    o.requested.insert(user, true);
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("[action] follow: {e}");
                    match before_f {
                        Some(b) => drop(o.following.insert(user, b)),
                        None => drop(o.following.remove(&user)),
                    }
                    match before_r {
                        Some(b) => drop(o.requested.insert(user, b)),
                        None => drop(o.requested.remove(&user)),
                    }
                    crate::shell::toast_with(cx, if on { "Couldn't follow" } else { "Couldn't unfollow" }, "Instagram didn't take it.", 3, "Retry", move |cx| set_following_hint(cx, user, on, private));
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn is_reposted(cx: &App, post: u64) -> bool {
    overrides(cx).reposted.get(&post).copied().unwrap_or(false)
}

/// Repost / undo, shown at once and reverted with a toast if Instagram refuses.
pub fn set_reposted(cx: &mut App, post: &Post, on: bool) {
    let (id, p) = (post.id, post.clone());
    let before = overrides(cx).reposted.get(&id).copied();
    cx.global_mut::<Overrides>().reposted.insert(id, on);
    crate::shell::toast(cx, if on { "Reposted" } else { "Repost removed" }, "", 0);
    // The Reposts tab was cached when first opened.
    crate::profile::reload(cx);
    cx.refresh_windows();
    let again = p.clone();
    act_or_retry(
        cx,
        if on { "repost" } else { "remove the repost" },
        move |cx| match before {
            Some(b) => drop(cx.global_mut::<Overrides>().reposted.insert(id, b)),
            None => drop(cx.global_mut::<Overrides>().reposted.remove(&id)),
        },
        move |d| d.set_repost(&p, on),
        Some(std::rc::Rc::new(move |cx: &mut App| set_reposted(cx, &again, on))),
    );
}

pub fn set_liked(cx: &mut App, post: &Post, on: bool) {
    let (id, p) = (post.id, post.clone());
    let before = overrides(cx).liked.get(&id).copied();
    cx.global_mut::<Overrides>().liked.insert(id, on);
    cx.refresh_windows();
    let again = p.clone();
    act_or_retry(
        cx,
        if on { "like" } else { "unlike" },
        move |cx| match before {
            Some(b) => drop(cx.global_mut::<Overrides>().liked.insert(id, b)),
            None => drop(cx.global_mut::<Overrides>().liked.remove(&id)),
        },
        move |d| d.set_like(&p, on),
        Some(std::rc::Rc::new(move |cx: &mut App| set_liked(cx, &again, on))),
    );
}

pub fn set_saved(cx: &mut App, post: &Post, on: bool) {
    let (id, p) = (post.id, post.clone());
    let before = overrides(cx).saved.get(&id).copied();
    cx.global_mut::<Overrides>().saved.insert(id, on);
    cx.refresh_windows();
    let again = p.clone();
    act_or_retry(
        cx,
        if on { "save" } else { "unsave" },
        move |cx| match before {
            Some(b) => drop(cx.global_mut::<Overrides>().saved.insert(id, b)),
            None => drop(cx.global_mut::<Overrides>().saved.remove(&id)),
        },
        move |d| d.set_saved(&p, on),
        Some(std::rc::Rc::new(move |cx: &mut App| set_saved(cx, &again, on))),
    );
}

/// A story frame was shown: grey ring everywhere now, and tell Instagram (fire-and-forget).
pub fn mark_story_seen(cx: &mut App, story: &Story, segment: usize) {
    cx.global_mut::<Overrides>().seen_stories.insert(story.user);
    let (source, s) = (cx.global::<Data>().0.clone(), story.clone());
    cx.background_executor().spawn(async move { source.mark_story_seen(&s, segment) }).detach();
}

#[derive(Clone, Debug)]
pub struct CommentData {
    /// Instagram's comment id (live), or a mock index; empty for your not-yet-confirmed comments.
    pub key: String,
    pub user: u64,
    pub text: String,
    pub at: i64,
    pub likes: u64,
    pub replies: u64,
    /// A GIF / sticker comment: its animation url and width / height.
    pub gif: Option<(String, f32)>,
}

#[derive(Clone, Debug)]
pub struct ProfileData {
    pub bio: String,
    pub posts: u64,
    pub followers: u64,
    pub following: u64,
    pub is_private: bool,
    pub verified: bool,
    pub you_follow: bool,
    /// Your follow request is pending (private account).
    pub requested: bool,
    pub grid: Vec<Post>,
    /// Where the posts grid continues (`None`: it's all there).
    pub grid_next: Option<String>,
    pub highlights: Vec<HighlightData>,
}

#[derive(Clone, Debug)]
pub struct HighlightData {
    pub key: String,
    pub title: String,
    /// Cover image seed.
    pub cover: u64,
}

/// One notification row; `user` indexes the `Users` table.
#[derive(Clone, Debug)]
pub struct ActivityItem {
    pub user: u64,
    /// Instagram's sentence, usually starting with the username.
    pub text: String,
    pub at: i64,
    /// Post thumbnail image seed, when the notification is about a post.
    pub thumb: Option<u64>,
    /// Follow notifications: whether you follow them back.
    pub following: Option<bool>,
    /// The post it's about (Instagram media id), so a click can open it.
    pub post: Option<String>,
    /// A story notification: its reel and the frame (media id) to start on.
    pub story: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Suggestion {
    pub user: u64,
    /// "Followed by x + 2 more"
    pub context: String,
    /// Avatar image seeds for the small facepile.
    pub facepile: Vec<u64>,
}

/// The active data source, shared by all views.
#[derive(Clone)]
pub struct Data(pub Arc<dyn DataSource>);
impl Global for Data {}

/// Users are needed everywhere and cheap to generate, so they are loaded synchronously at startup.
pub struct Users(pub Arc<Vec<User>>);
impl Global for Users {}

/// Re-read the user table after a load: live sources discover users as content arrives.
pub fn refresh_users(cx: &mut App) {
    let users = cx.global::<Data>().0.users();
    cx.set_global(Users(Arc::new(users)));
}

pub fn user(cx: &App, id: u64) -> &User {
    let users = &cx.global::<Users>().0;
    &users[id as usize % users.len()]
}
