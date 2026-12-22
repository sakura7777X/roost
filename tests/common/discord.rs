//! A small Discord: one guild, tokens, messages, attachments, and trouble on demand.
use std::{
    collections::{HashMap, VecDeque},
    net::TcpListener,
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{
    Json, Router,
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, patch},
};
use serde_json::{Value, json};
use shared::{discord::snowflake, now};

pub const CHANNELS: [&str; 6] = ["大厅", "文件", "审批", "看板", "告警", "项目"];

#[derive(Default)]
pub struct World {
    /// Token to `(user id, name)`.
    pub bots: HashMap<String, (String, String)>,
    /// Channel id to messages, oldest first.
    pub messages: HashMap<String, Vec<Value>>,
    files: HashMap<String, Vec<u8>>,
    sequence: u64,
    /// Answers given, in turn, instead of accepting a message: `(status, code)`.
    pub refuse_posts: VecDeque<(u16, i64)>,
    /// How many more requests are told to slow down.
    pub busy: u32,
    pub requests: Vec<String>,
    /// What Telegram's HTTP side reports to a bot that asks for news.
    pub tg_updates: Vec<Value>,
}

#[derive(Clone)]
pub struct Fake {
    pub url: String,
    world: Arc<Mutex<World>>,
}

impl Fake {
    pub fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let fake = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            world: Default::default(),
        };
        let router = Router::new()
            .route("/users/@me", get(me))
            .route("/guilds/900/channels", get(channels))
            .route("/channels/{channel}/messages", get(list).post(post))
            .route(
                "/channels/{channel}/messages/{id}",
                get(one).merge(patch(edit)).delete(delete),
            )
            .route("/files/{id}", get(download))
            .route("/city/{ip}", get(city))
            .route("/{bot}/{method}", axum::routing::post(telegram))
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(fake.clone());
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, router).await.unwrap();
            })
        });
        fake
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a bot and returns its token. A second call replaces the first token.
    pub fn bot(&self, name: &str) -> String {
        let mut world = self.world();
        world.sequence += 1;
        let token = format!("SECRET-{}", world.sequence);
        let known = world.bots.values().find(|b| b.1 == name).cloned();
        let bot = known.unwrap_or((format!("70{}", world.sequence), name.into()));
        world.bots.retain(|_, b| b.1 != name);
        world.bots.insert(token.clone(), bot);
        token
    }

    pub fn channel(name: &str) -> String {
        let at = CHANNELS.iter().position(|c| *c == name).unwrap();
        format!("{}", 100 + at)
    }

    /// A message from a person, sent now.
    pub fn person_says(&self, channel: &str, text: &str, files: &[(&str, &[u8])]) -> u64 {
        self.at(now(), channel, text, files)
    }
    pub fn at(&self, at: i64, channel: &str, text: &str, files: &[(&str, &[u8])]) -> u64 {
        let files = files
            .iter()
            .map(|(name, data)| (name.to_string(), data.to_vec()))
            .collect();
        let payload = json!({"content":text});
        let author = json!({"id":"1","username":"zhuren","global_name":"主人"});
        let m = self.add(
            snowflake(at),
            &Self::channel(channel),
            author,
            payload,
            files,
        );
        m["id"].as_str().unwrap().parse().unwrap()
    }

    pub fn messages(&self, channel: &str) -> Vec<Value> {
        self.world()
            .messages
            .get(&Self::channel(channel))
            .cloned()
            .unwrap_or_default()
    }

    fn add(
        &self,
        base: u64,
        channel: &str,
        author: Value,
        payload: Value,
        files: Vec<(String, Vec<u8>)>,
    ) -> Value {
        let mut world = self.world();
        world.sequence += 1;
        let id = (base + world.sequence).to_string();
        let mut attachments = vec![];
        for (n, (name, data)) in files.into_iter().enumerate() {
            let key = format!("{id}-{n}");
            attachments.push(json!({"id":key,"filename":name,"size":data.len(),
                "url":format!("{}/files/{key}?hm=SIGNATURE", self.url)}));
            world.files.insert(key, data);
        }
        let text = payload["content"].as_str().unwrap_or_default();
        let mentions: Vec<_> = world
            .bots
            .values()
            .filter(|(id, _)| text.contains(&format!("<@{id}>")))
            .map(|(id, name)| json!({"id":id,"username":name,"bot":true}))
            .collect();
        let message = json!({"id":id,"channel_id":channel,"author":author,"content":text,
            "embeds":payload["embeds"].as_array().cloned().unwrap_or_default(),
            "attachments":attachments,"mentions":mentions,
            "message_reference":payload["message_reference"],
            "allowed_mentions":payload["allowed_mentions"]});
        let list = world.messages.entry(channel.into()).or_default();
        list.push(message.clone());
        list.sort_by_key(number);
        message
    }

    fn enter(&self, h: &HeaderMap, what: String) -> Result<Value, Response> {
        let mut world = self.world();
        world.requests.push(what);
        if world.busy > 0 {
            world.busy -= 1;
            let body = json!({"message":"slow down","retry_after":0.05,"global":false});
            return Err((StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response());
        }
        let token = h
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bot "));
        match token.and_then(|t| world.bots.get(t)) {
            Some((id, name)) => Ok(json!({"id":id,"username":name,"bot":true})),
            None => Err(refuse(401, 0)),
        }
    }
}

fn number(m: &Value) -> u64 {
    m["id"].as_str().unwrap().parse().unwrap()
}

fn refuse(status: u16, code: i64) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    (status, Json(json!({"message":"no","code":code}))).into_response()
}

type Answer = Result<Json<Value>, Response>;

async fn me(State(fake): State<Fake>, h: HeaderMap) -> Answer {
    Ok(Json(fake.enter(&h, "me".into())?))
}

async fn channels(State(fake): State<Fake>, h: HeaderMap) -> Answer {
    fake.enter(&h, "channels".into())?;
    let world = fake.world();
    let mut list: Vec<_> = CHANNELS
        .iter()
        .enumerate()
        .map(|(n, name)| {
            let id = Fake::channel(name);
            let last = world.messages.get(&id).and_then(|m| m.last());
            json!({"id":id,"name":name,"type":0,"position":n,
                "last_message_id":last.map(|m| m["id"].clone())})
        })
        .collect();
    list.push(json!({"id":"199","name":"语音","type":2,"position":99}));
    Ok(Json(json!(list)))
}

async fn list(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path(channel): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Answer {
    fake.enter(&h, format!("list {channel} {q:?}"))?;
    let limit: usize = q["limit"].parse().unwrap();
    assert!((1..=100).contains(&limit));
    let side = |k: &str| q.get(k).map(|v| v.parse::<u64>().unwrap());
    let world = fake.world();
    let all = world.messages.get(&channel).cloned().unwrap_or_default();
    let mut found: Vec<Value> = match (side("after"), side("before")) {
        // The ones right after it, not the newest ones.
        (Some(id), _) => all
            .into_iter()
            .filter(|m| number(m) > id)
            .take(limit)
            .collect(),
        (_, before) => {
            let id = before.unwrap_or(u64::MAX);
            let older: Vec<_> = all.into_iter().filter(|m| number(m) < id).collect();
            older[older.len().saturating_sub(limit)..].to_vec()
        }
    };
    found.reverse();
    Ok(Json(json!(found)))
}

async fn one(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path((channel, id)): Path<(String, String)>,
) -> Answer {
    fake.enter(&h, format!("one {channel}"))?;
    let world = fake.world();
    let all = world.messages.get(&channel);
    all.and_then(|all| all.iter().find(|m| m["id"] == id.as_str()))
        .map(|m| Json(m.clone()))
        .ok_or_else(|| refuse(404, 10008))
}

async fn post(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path(channel): Path<String>,
    request: Request,
) -> Answer {
    let author = fake.enter(&h, format!("post {channel}"))?;
    let kind = h[header::CONTENT_TYPE].to_str().unwrap().to_owned();
    let (mut payload, mut files) = (json!({}), vec![]);
    if kind.starts_with("multipart/") {
        let mut form = Multipart::from_request(request, &()).await.unwrap();
        while let Some(field) = form.next_field().await.unwrap() {
            if field.name() == Some("payload_json") {
                payload = serde_json::from_str(&field.text().await.unwrap()).unwrap();
            } else {
                assert_eq!(field.name().unwrap(), format!("files[{}]", files.len()));
                let name = field.file_name().unwrap().to_owned();
                files.push((name, field.bytes().await.unwrap().to_vec()));
            }
        }
    } else {
        payload = Json::<Value>::from_request(request, &()).await.unwrap().0;
    }
    if let Some((status, code)) = fake.world().refuse_posts.pop_front() {
        return Err(refuse(status, code));
    }
    let text = payload["content"].as_str().unwrap_or_default();
    if text.chars().count() > 2000 {
        return Err(refuse(400, 50035));
    }
    Ok(Json(fake.add(
        snowflake(now()),
        &channel,
        author,
        payload,
        files,
    )))
}

async fn edit(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path((channel, id)): Path<(String, String)>,
    Json(payload): Json<Value>,
) -> Answer {
    fake.enter(&h, format!("edit {channel}"))?;
    let mut world = fake.world();
    let all = world.messages.entry(channel).or_default();
    let Some(m) = all.iter_mut().find(|m| m["id"] == id.as_str()) else {
        return Err(refuse(404, 10008));
    };
    m["content"] = payload["content"].clone();
    Ok(Json(m.clone()))
}

async fn delete(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path((channel, id)): Path<(String, String)>,
) -> Result<StatusCode, Response> {
    fake.enter(&h, format!("delete {channel}"))?;
    let mut world = fake.world();
    let all = world.messages.entry(channel).or_default();
    all.retain(|m| m["id"] != id.as_str());
    Ok(StatusCode::NO_CONTENT)
}

async fn download(
    State(fake): State<Fake>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(q["hm"], "SIGNATURE");
    assert!(
        !h.contains_key(header::AUTHORIZATION),
        "token sent to the CDN"
    );
    match fake.world().files.get(&id) {
        Some(data) => data.clone().into_response(),
        None => refuse(404, 0),
    }
}

/// The service that knows where an address is.
async fn city(State(fake): State<Fake>, Path(ip): Path<String>) -> Json<Value> {
    fake.world().requests.push(format!("city {ip}"));
    Json(json!({"success":true,"city":"柏林","country":"澳大利亚"}))
}

/// Telegram's HTTP interface, as far as setting up needs it.
async fn telegram(
    State(fake): State<Fake>,
    Path((bot, method)): Path<(String, String)>,
    Json(q): Json<Value>,
) -> Answer {
    if !bot.starts_with("botTG-SECRET-") {
        return Err(refuse(401, 0));
    }
    if method == "getMe" {
        return Ok(Json(json!({"ok":true,"result":{"username":"cangku_bot"}})));
    }
    let offset = q["offset"].as_i64().unwrap();
    let updates = fake.world().tg_updates.clone();
    if offset < 0 {
        return Ok(Json(
            json!({"ok":true,"result":updates.last().into_iter().collect::<Vec<_>>()}),
        ));
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let fresh = |u: &&Value| u["update_id"].as_i64().unwrap() >= offset;
    let found: Vec<_> = updates.iter().filter(fresh).collect();
    Ok(Json(json!({"ok":true,"result":found})))
}
