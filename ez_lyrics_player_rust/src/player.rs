use crate::lyrics::fetch_track_bundle;
use crate::state::{user_playlists_path, PlaylistTrack, SharedState, UserPlaylist};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;

const CREATE_NO_WINDOW: u32 = 0x08000000;

fn http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .pool_max_idle_per_host(12)
            .timeout(Duration::from_secs(5))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36")
            .build()
            .unwrap()
    })
}

pub async fn resolve_audio_stream(state: &SharedState, title: &str, artist: &str) -> Option<String> {
    let key = format!("{}::{}", artist.trim().to_lowercase(), title.trim().to_lowercase());
    {
        let st = state.lock().unwrap();
        if let Some(cached) = st.stream_cache.get(&key) {
            return Some(cached.clone());
        }
    }

    let main_artist = artist.split(',').next().unwrap_or(artist).trim();
    let query = if !main_artist.is_empty() {
        format!("ytsearch1:{} - {} audio", main_artist, title.trim())
    } else {
        format!("ytsearch1:{} audio", title.trim())
    };
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let local_ytdlp = exe_dir.join("yt-dlp.exe");

    let args = [
        "-f",
        "bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio",
        "--get-url",
        "--no-playlist",
        "--no-warnings",
        "--default-search",
        "ytsearch",
        &query,
    ];

    let output = if local_ytdlp.exists() {
        Command::new(&local_ytdlp)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await
            .ok()
    } else {
        // Try yt-dlp on PATH first, then python -m yt_dlp
        let direct = Command::new("yt-dlp")
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await
            .ok()
            .filter(|o| o.status.success());

        if direct.is_some() {
            direct
        } else {
            let mut py_args = vec!["-m", "yt_dlp"];
            py_args.extend_from_slice(&args);
            Command::new("python")
                .args(&py_args)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .await
                .ok()
        }
    };

    if let Some(out) = output {
        if out.status.success() {
            let url = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim())
                .find(|l| l.starts_with("http"))
                .map(|l| l.to_string());
            if let Some(u) = url {
                let mut st = state.lock().unwrap();
                if st.stream_cache.len() >= 128 {
                    if let Some(k) = st.stream_cache.keys().next().cloned() {
                        st.stream_cache.remove(&k);
                    }
                }
                st.stream_cache.insert(key, u.clone());
                return Some(u);
            }
        }
    }
    None
}

pub async fn play_standalone_song(
    state: SharedState,
    title: String,
    artist: String,
    duration: f64,
    album: String,
    uri: String,
) -> Value {
    if uri.starts_with("spotify:track:") {
        if let Some(tid) = uri.split(':').last() {
            let mut st = state.lock().unwrap();
            st.current_track_id = tid.to_string();
        }
    }

    let (stream_url, (cover, dom_color, lyrics)) = tokio::join!(
        resolve_audio_stream(&state, &title, &artist),
        fetch_track_bundle(&state, &artist, &title, duration, &album)
    );

    if let Some(url) = stream_url {
        let new_ver = {
            let mut st = state.lock().unwrap();
            st.is_standalone_active = true;
            st.current_track = title.clone();
            st.current_artist = artist.clone();
            st.current_album = album.clone();
            st.album_cover = cover.clone();
            st.dominant_color = dom_color.clone();
            st.lyrics = lyrics.clone();
            st.duration = if duration > 1.0 { duration } else { 180.0 };
            st.base_pos = 0.0;
            st.is_playing = false;
            st.version += 1;
            st.version
        };
        return json!({
            "version": new_ver,
            "url": url,
            "title": title,
            "artist": artist,
            "cover": cover,
            "dominant_color": dom_color,
            "lyrics": lyrics,
            "duration": if duration > 1.0 { duration } else { 180.0 },
            "bpm": 0,
            "key": ""
        });
    }
    json!({ "error": "Stream unavailable" })
}

pub async fn prefetch_track(
    state: SharedState,
    title: String,
    artist: String,
    duration: f64,
    album: String,
) {
    let _ = tokio::join!(
        resolve_audio_stream(&state, &title, &artist),
        fetch_track_bundle(&state, &artist, &title, duration, &album)
    );
}

pub async fn search_songs(query: String) -> Value {
    let client = http_client();
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    let (itunes_res, deezer_res) = tokio::join!(
        client
            .get("https://itunes.apple.com/search")
            .query(&[("term", query.as_str()), ("entity", "song"), ("limit", "10")])
            .send(),
        client
            .get("https://api.deezer.com/search")
            .query(&[("q", query.as_str()), ("limit", "8")])
            .send()
    );

    if let Ok(resp) = itunes_res {
        if let Ok(json) = resp.json::<Value>().await {
            if let Some(arr) = json.get("results").and_then(|v| v.as_array()) {
                for item in arr {
                    let title = item.get("trackName").and_then(|v| v.as_str()).unwrap_or("").trim();
                    let artist = item.get("artistName").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() || artist.is_empty() {
                        continue;
                    }
                    let k = format!("{}::{}", title.to_lowercase(), artist.to_lowercase());
                    if seen.insert(k) {
                        let cover = item
                            .get("artworkUrl100")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .replace("100x100bb", "300x300bb");
                        let dur = item.get("trackTimeMillis").and_then(|v| v.as_f64()).unwrap_or(180000.0) / 1000.0;
                        let album = item.get("collectionName").and_then(|v| v.as_str()).unwrap_or("");
                        results.push(json!({
                            "title": title,
                            "artist": artist,
                            "album": album,
                            "duration": dur,
                            "cover": cover
                        }));
                    }
                }
            }
        }
    }

    if let Ok(resp) = deezer_res {
        if let Ok(json) = resp.json::<Value>().await {
            if let Some(arr) = json.get("data").and_then(|v| v.as_array()) {
                for item in arr {
                    let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                    let artist = item.pointer("/artist/name").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() || artist.is_empty() {
                        continue;
                    }
                    let k = format!("{}::{}", title.to_lowercase(), artist.to_lowercase());
                    if seen.insert(k) {
                        let cover = item.pointer("/album/cover_medium").and_then(|v| v.as_str()).unwrap_or("");
                        let dur = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(180.0);
                        let album = item.pointer("/album/title").and_then(|v| v.as_str()).unwrap_or("");
                        results.push(json!({
                            "title": title,
                            "artist": artist,
                            "album": album,
                            "duration": dur,
                            "cover": cover
                        }));
                    }
                }
            }
        }
    }

    json!(results)
}

pub async fn get_recommended_songs(title: String, artist: String) -> Value {
    let client = http_client();
    let cur_low = title.trim().to_lowercase();
    let main_artist = artist.split(',').next().unwrap_or(&artist).trim();
    let mut recs = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(cur_low.clone());

    // 1. Find artist on Deezer and fetch related artists' top tracks
    if let Ok(resp) = client
        .get("https://api.deezer.com/search/artist")
        .query(&[("q", main_artist), ("limit", "1")])
        .send()
        .await
    {
        if let Ok(json) = resp.json::<Value>().await {
            if let Some(aid) = json.pointer("/data/0/id").and_then(|v| v.as_u64()) {
                if let Ok(rel_resp) = client
                    .get(format!("https://api.deezer.com/artist/{}/related", aid))
                    .query(&[("limit", "4")])
                    .send()
                    .await
                {
                    if let Ok(rel_json) = rel_resp.json::<Value>().await {
                        if let Some(rel_arr) = rel_json.get("data").and_then(|v| v.as_array()) {
                            for ra in rel_arr.iter().take(3) {
                                if let Some(rid) = ra.get("id").and_then(|v| v.as_u64()) {
                                    if let Ok(tr_resp) = client
                                        .get(format!("https://api.deezer.com/artist/{}/top", rid))
                                        .query(&[("limit", "4")])
                                        .send()
                                        .await
                                    {
                                        if let Ok(tr_json) = tr_resp.json::<Value>().await {
                                            if let Some(tracks) = tr_json.get("data").and_then(|v| v.as_array()) {
                                                for t in tracks {
                                                    let tt = t.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                                                    let ta = t.pointer("/artist/name").and_then(|v| v.as_str()).unwrap_or("").trim();
                                                    if !tt.is_empty() && seen.insert(tt.to_lowercase()) {
                                                        recs.push(json!({
                                                            "title": tt,
                                                            "artist": ta,
                                                            "album": t.pointer("/album/title").and_then(|v| v.as_str()).unwrap_or(""),
                                                            "duration": t.get("duration").and_then(|v| v.as_f64()).unwrap_or(180.0),
                                                            "cover": t.pointer("/album/cover_medium").and_then(|v| v.as_str()).unwrap_or("")
                                                        }));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback: iTunes songs by same artist
    if recs.len() < 4 {
        if let Ok(resp) = client
            .get("https://itunes.apple.com/search")
            .query(&[("term", main_artist), ("entity", "song"), ("limit", "10")])
            .send()
            .await
        {
            if let Ok(json) = resp.json::<Value>().await {
                if let Some(arr) = json.get("results").and_then(|v| v.as_array()) {
                    for item in arr {
                        let tt = item.get("trackName").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let ta = item.get("artistName").and_then(|v| v.as_str()).unwrap_or("").trim();
                        if !tt.is_empty() && seen.insert(tt.to_lowercase()) {
                            recs.push(json!({
                                "title": tt,
                                "artist": ta,
                                "album": item.get("collectionName").and_then(|v| v.as_str()).unwrap_or(""),
                                "duration": item.get("trackTimeMillis").and_then(|v| v.as_f64()).unwrap_or(180000.0) / 1000.0,
                                "cover": item.get("artworkUrl100").and_then(|v| v.as_str()).unwrap_or("").replace("100x100bb", "300x300bb")
                            }));
                        }
                    }
                }
            }
        }
    }

    json!(recs)
}

fn load_all_playlists_from_disk() -> Vec<UserPlaylist> {
    let mut pls = Vec::new();
    let mut seen = HashSet::new();

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));

    for candidate in [user_playlists_path(), exe_dir.join("playlists.json")] {
        if let Ok(raw) = fs::read_to_string(&candidate) {
            if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&raw) {
                for item in arr {
                    let uri = item.get("uri").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let id = item
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| uri.split(':').last().unwrap_or("pl").to_string());
                    if id.is_empty() || !seen.insert(id.clone()) {
                        continue;
                    }
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("Playlist").to_string();
                    let mut tracks = Vec::new();
                    if let Some(t_arr) = item.get("tracks").and_then(|v| v.as_array()) {
                        for t in t_arr {
                            let tt = t.get("title").or_else(|| t.get("name")).and_then(|v| v.as_str()).unwrap_or("").trim();
                            let ta = if let Some(a) = t.get("artist").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                                a.trim().to_string()
                            } else if let Some(arr) = t.get("artists").and_then(|v| v.as_array()) {
                                arr.iter()
                                    .filter_map(|x| x.as_str().or_else(|| x.get("name").and_then(|n| n.as_str())))
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            } else {
                                t.get("subtitle").and_then(|v| v.as_str()).unwrap_or("").trim().to_string()
                            };
                            if !tt.is_empty() {
                                tracks.push(PlaylistTrack {
                                    title: tt.to_string(),
                                    artist: ta,
                                    album: t.get("album").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                    duration: t.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
                                    uri: t.get("uri").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                    cover: t.get("cover").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                });
                            }
                        }
                    }
                    pls.push(UserPlaylist {
                        id: id.clone(),
                        name,
                        uri: if uri.is_empty() { format!("spotify:playlist:{}", id) } else { uri },
                        tracks,
                    });
                }
            }
        }
    }
    pls
}

pub fn get_user_playlists_json() -> Value {
    let pls = load_all_playlists_from_disk();
    let out: Vec<Value> = pls
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "uri": p.uri,
                "track_count": p.tracks.len()
            })
        })
        .collect();
    json!(out)
}

pub fn get_playlist_items_json(uri: &str) -> Value {
    let pls = load_all_playlists_from_disk();
    for p in pls {
        if p.uri == uri || p.id == uri || uri.ends_with(&p.id) {
            return json!(p.tracks);
        }
    }
    json!([])
}

pub async fn import_spotify_playlist(url_or_uri: String) -> Value {
    static PL_RE: OnceLock<Regex> = OnceLock::new();
    let re = PL_RE.get_or_init(|| Regex::new(r"(?:playlist[:/])([A-Za-z0-9]{10,})").unwrap());
    let Some(cap) = re.captures(url_or_uri.trim()) else {
        return json!({ "ok": false, "error": "Invalid Spotify playlist link" });
    };
    let pid = cap[1].to_string();
    let embed_url = format!("https://open.spotify.com/embed/playlist/{}", pid);

    let html = match http_client().get(&embed_url).send().await {
        Ok(r) if r.status().is_success() => match r.text().await {
            Ok(t) => t,
            Err(_) => return json!({ "ok": false, "error": "Failed reading playlist page" }),
        },
        _ => return json!({ "ok": false, "error": "Playlist must be public" }),
    };

    static NEXT_RE: OnceLock<Regex> = OnceLock::new();
    let nre = NEXT_RE.get_or_init(|| {
        Regex::new(r#"(?s)<script\s+id="__NEXT_DATA__"\s+type="application/json">(.*?)</script>"#).unwrap()
    });
    let Some(ncap) = nre.captures(&html) else {
        return json!({ "ok": false, "error": "Could not parse Spotify playlist data" });
    };
    let Ok(data) = serde_json::from_str::<Value>(&ncap[1]) else {
        return json!({ "ok": false, "error": "Malformed playlist JSON" });
    };

    let entity = data.pointer("/props/pageProps/state/data/entity");
    let pname = entity
        .and_then(|e| e.get("name").or_else(|| e.get("title")))
        .and_then(|v| v.as_str())
        .unwrap_or("Imported Playlist")
        .to_string();

    let mut tracks = Vec::new();
    if let Some(list) = entity.and_then(|e| e.get("trackList")).and_then(|v| v.as_array()) {
        for t in list {
            let tt = t.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            let ta = t.get("subtitle").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dur = t.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
            let uri = t.get("uri").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !tt.is_empty() {
                tracks.push(PlaylistTrack {
                    title: tt.to_string(),
                    artist: ta.to_string(),
                    album: String::new(),
                    duration: dur,
                    uri,
                    cover: String::new(),
                });
            }
        }
    }

    if tracks.is_empty() {
        return json!({ "ok": false, "error": "No tracks found in playlist" });
    }

    let count = tracks.len();
    let new_pl = UserPlaylist {
        id: pid.clone(),
        name: pname.clone(),
        uri: format!("spotify:playlist:{}", pid),
        tracks,
    };

    // Save to ~/.ez_lyrics_playlists.json (updating existing if same id)
    let mut existing = load_all_playlists_from_disk();
    existing.retain(|p| p.id != pid);
    existing.insert(0, new_pl);
    if let Ok(text) = serde_json::to_string_pretty(&existing) {
        let _ = fs::write(user_playlists_path(), text);
    }

    json!({ "ok": true, "name": pname, "count": count })
}
