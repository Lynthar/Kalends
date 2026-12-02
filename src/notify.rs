use anyhow::{anyhow, Result};
use chrono::{NaiveDate, NaiveDateTime};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::{db, engine, settings, Db};

#[derive(Clone)]
pub struct TelegramCfg {
    pub bot_token: String,
    pub chat_id: String,
    pub proxy: String,
}

#[derive(Clone)]
pub struct EmailCfg {
    pub host: String,
    pub port: u16,
    pub starttls: bool,
    pub username: String,
    pub password: String,
    pub from: String,
    pub to: String,
}

/// # Errors
/// 设置读不出来是 `Err`，不折成「渠道没开」——那样提醒会静默停摆、日志零字。
/// `Ok(None)` 只表示渠道关着、存着的值不是 JSON，或必填项没填全。
pub fn telegram_cfg(conn: &Connection) -> Result<Option<TelegramCfg>> {
    let outbound = db::get_setting(conn, "meta.proxy")?.unwrap_or_default();
    Ok(db::get_setting(conn, "notify.telegram")?.and_then(|raw| telegram_cfg_from(&raw, &outbound)))
}

/// 从一份渠道配置串解析；渠道关着、不是 JSON 或必填项没填全都是 None。
/// 自己那栏代理留空就沿用出网代理 `outbound`：配了出网代理的人多半就是连不上 Telegram 的人。
pub fn telegram_cfg_from(raw: &str, outbound: &str) -> Option<TelegramCfg> {
    let v = serde_json::from_str::<Value>(raw).ok()?;
    if !v["enabled"].as_bool().unwrap_or(false) {
        return None;
    }
    let cfg = TelegramCfg {
        bot_token: v["bot_token"].as_str().unwrap_or("").trim().to_string(),
        chat_id: v["chat_id"].as_str().unwrap_or("").trim().to_string(),
        proxy: Some(v["proxy"].as_str().unwrap_or("").trim())
            .filter(|p| !p.is_empty())
            .unwrap_or(outbound.trim())
            .to_string(),
    };
    (!cfg.bot_token.is_empty() && !cfg.chat_id.is_empty()).then_some(cfg)
}

/// # Errors
/// 同 `telegram_cfg`：读不出设置是 `Err`，不是「渠道没开」。
pub fn email_cfg(conn: &Connection) -> Result<Option<EmailCfg>> {
    Ok(db::get_setting(conn, "notify.email")?.and_then(|raw| email_cfg_from(&raw)))
}

/// 同 `telegram_cfg_from`。
pub fn email_cfg_from(raw: &str) -> Option<EmailCfg> {
    let v = serde_json::from_str::<Value>(raw).ok()?;
    if !v["enabled"].as_bool().unwrap_or(false) {
        return None;
    }
    let cfg = EmailCfg {
        host: v["host"].as_str().unwrap_or("").trim().to_string(),
        // 超出 u16 的端口按没填算，回落默认——`as u16` 会环绕成一个没人配过的端口号
        port: v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or_else(settings::smtp_port_default),
        starttls: v["starttls"].as_bool().unwrap_or(false),
        username: v["username"].as_str().unwrap_or("").trim().to_string(),
        password: v["password"].as_str().unwrap_or("").to_string(),
        from: v["from"].as_str().unwrap_or("").trim().to_string(),
        to: v["to"].as_str().unwrap_or("").trim().to_string(),
    };
    (!cfg.host.is_empty() && !cfg.from.is_empty() && !cfg.to.is_empty()).then_some(cfg)
}

/// 出网请求（Telegram / 汇率 / 取图标共用）。**必须带超时**：reqwest 默认既没有连接超时
/// 也没有总超时，而通知调度器是一条条顺序 await 的——一根挂死的连接能把之后所有提醒
/// 拖到下次重启，日志里还什么都看不到。
pub fn http_client(proxy: &str) -> Result<reqwest::Client> {
    build_client(proxy, true, None)
}

/// 不跟重定向、且把目标主机钉死在一个已校验地址上的客户端（取图标那条路每跳都要
/// 校验并钉地址，见 `collections::resolve_public`）。只校验不钉的话 reqwest 会再解析
/// 一次，两次之间 DNS 可以翻脸；`resolve` 只改地址，TLS 的 SNI 与证书校验按原主机名走。
pub fn http_client_pinned(proxy: &str, host: &str, addr: std::net::SocketAddr) -> Result<reqwest::Client> {
    build_client(proxy, false, Some((host, addr)))
}

fn build_client(
    proxy: &str,
    follow: bool,
    pin: Option<(&str, std::net::SocketAddr)>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30)) // 含响应体，图标下载也走这条
        .redirect(if follow {
            reqwest::redirect::Policy::default()
        } else {
            reqwest::redirect::Policy::none()
        });
    if let Some((host, addr)) = pin {
        builder = builder.resolve(host, addr);
    }
    if !proxy.is_empty() {
        // 存量里可能还躺着写入口收紧之前的坏串：认不出的协议宁可报错也别静默直连
        settings::proxy(proxy)?;
        // 配了代理时域名由代理解析，钉地址不生效——那种部署的出口管控在代理侧
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    Ok(builder.build()?)
}

/// 整段读进来，累计超限就断开并报错（读完再判等于白读）。reqwest 没有默认上限，
/// 唯一边界是 30s 总超时＝「带宽 × 30s」全进内存——容器内存配额常只有几百 MB，
/// OOM kill 会把通知调度一起带走。取图标与拉汇率都走它。
pub async fn body_capped(resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let too_big = || format!("响应体超过 {} KB", limit >> 10);
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(too_big());
    }
    let mut resp = resp;
    let mut out = Vec::new();
    // 错误里的网址要摘掉：Telegram 的网址带着 bot token，而这串文案会进错误链
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("读取失败：{}", e.without_url()))? {
        if out.len() + chunk.len() > limit {
            return Err(too_big());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Telegram sendMessage 的上限是 4096 字符；留余量按 3500 切，摘要条目多时才用得上。
const TG_CHUNK: usize = 3500;

/// 按行拼片，每片不超过 `limit` 个字符（按字符数不按字节——上限是字符计的，
/// 中文按字节切会把限额缩成三分之一）；单行超限时按字符硬切。
fn chunk_text(text: &str, limit: usize) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= limit {
            pieces.push(line.to_string());
        } else {
            pieces.extend(chars.chunks(limit).map(|c| c.iter().collect::<String>()));
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut used = 0usize;
    for p in pieces {
        let n = p.chars().count();
        if !cur.is_empty() && used + 1 + n > limit {
            out.push(cur.join("\n"));
            cur.clear();
            used = 0;
        }
        used += n + usize::from(!cur.is_empty());
        cur.push(p);
    }
    out.push(cur.join("\n"));
    // 只剩空白的片 Telegram 拒收，一片被拒整条就失败、已发出的片随重试再发一遍；
    // 整条都是空白时留一片，让它照常被拒，别当成发出去了
    out.retain(|p| !p.trim().is_empty());
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub async fn send_telegram(cfg: &TelegramCfg, text: &str) -> Result<()> {
    let client = http_client(&cfg.proxy)?;
    for part in chunk_text(text, TG_CHUNK) {
        let resp = client
            .post(format!(
                "https://api.telegram.org/bot{}/sendMessage",
                cfg.bot_token
            ))
            .json(&serde_json::json!({ "chat_id": cfg.chat_id, "text": part }))
            .send()
            .await
            // 网址里带着 bot token，reqwest 的错误又会把网址原样带出来，而错误链
            // 会进 500 响应体与日志——先把网址摘掉再进链
            .map_err(|e| anyhow::Error::new(e.without_url()).context("telegram 请求失败"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = body_capped(resp, 64 << 10).await.unwrap_or_else(String::into_bytes);
            return Err(anyhow!("telegram {status}: {}", String::from_utf8_lossy(&body)));
        }
    }
    Ok(())
}

/// 一次 SMTP 会话的总截止。lettre 异步传输的 timeout 只管 TCP 连接，连上之后对端不说话就一直等，
/// 而调度器是顺序 await 的：卡住一封，其后所有渠道的提醒一起停。
const SMTP_BUDGET: std::time::Duration = std::time::Duration::from_mins(1);

pub async fn send_email(cfg: &EmailCfg, subject: &str, body: &str) -> Result<()> {
    send_email_within(cfg, subject, body, SMTP_BUDGET).await
}

async fn send_email_within(cfg: &EmailCfg, subject: &str, body: &str, budget: std::time::Duration) -> Result<()> {
    use lettre::message::header::ContentType;
    use lettre::message::Mailbox;
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

    let msg = Message::builder()
        .from(cfg.from.parse::<Mailbox>()?)
        .to(cfg.to.parse::<Mailbox>()?)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())?;
    let builder = if cfg.starttls {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host).map_err(|e| smtp_error(&e))?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host).map_err(|e| smtp_error(&e))?
    };
    // 连接阶段单独限时（lettre 缺省 60s，与下面的整段预算一样长，黑洞主机每封都要干等满）；
    // 用户名为空就别带凭据：无认证的内网中继会拒绝空 AUTH
    let builder = builder.port(cfg.port).timeout(Some(std::time::Duration::from_secs(10)));
    let transport = if cfg.username.is_empty() {
        builder.build()
    } else {
        builder
            .credentials(Credentials::new(cfg.username.clone(), cfg.password.clone()))
            .build()
    };
    match tokio::time::timeout(budget, transport.send(msg)).await {
        Ok(sent) => sent.map(drop).map_err(|e| {
            let e = smtp_error(&e);
            match tls_hint(&format!("{e:#}")) {
                Some(h) => e.context(h),
                None => e,
            }
        }),
        Err(_) => Err(anyhow!("邮件服务器连上了，但在时限内没有走完一次会话")),
    }
}

/// lettre 的 SMTP 错误文案已经逐层拼进了原因，又从 `source()` 再交一遍：原样进 anyhow 的话，
/// `{:#}` 会把每层原因重复一次。只取文案。
fn smtp_error(e: &lettre::transport::smtp::Error) -> anyhow::Error {
    anyhow!("{e}")
}

/// 把 rustls 的握手错误翻成能照着改的话；认不出就 None（原文照样在原因链里）。
/// 证书类只在 rustls 的「invalid peer certificate: 」之后找，别处碰巧带 Expired 之类字样的错误不算。
fn tls_hint(chain: &str) -> Option<&'static str> {
    if chain.contains("received corrupt message of type InvalidContentType") {
        return Some("对端没按 TLS 应答：多半是端口与 STARTTLS 对不上（465 不勾 STARTTLS，587 勾上）");
    }
    let (_, cert) = chain.split_once("invalid peer certificate: ")?;
    [
        ("UnknownIssuer", "证书追溯不到内置的公共根证书：自签名、私有 CA，或已被移出根证书库的 CA 都接不上"),
        ("CertDistrusted", "证书链里有已被撤销信任的 CA 证书：服务器得换一家 CA 的证书"),
        ("CaUsedAsEndEntity", "对端出示的是 CA 证书而不是服务器证书"),
        ("certificate not valid for name", "证书上的域名与填的服务器地址对不上"),
        ("NotValidForName", "证书上的域名与填的服务器地址对不上"),
        ("certificate expired", "服务器证书已过期"),
        ("Expired", "服务器证书已过期"),
    ]
    .into_iter()
    .find(|(word, _)| cert.contains(word))
    .map(|(_, hint)| hint)
}

/// 单条到期项的通知文案。
pub fn line(it: &Value) -> String {
    let days = it["days_left"].as_i64().unwrap_or(0);
    // 会自动续的那期不用人去付，说「到期」会让人以为得动手；逾期的那期不归自动续费管，照常说
    let end = if it["auto"].as_bool().unwrap_or(false) { "自动续费" } else { "到期" };
    let when = match days.cmp(&0) {
        Ordering::Greater => format!("{days} 天后{end}"),
        Ordering::Equal => format!("今天{end}"),
        Ordering::Less => format!("已过期 {} 天", -days),
    };
    let name = it["name"].as_str().unwrap_or("");
    let due = it["due"].as_str().unwrap_or("");
    let mut extra = String::new();
    if let (Some(p), Some(c)) = (it["price"].as_f64(), it["currency"].as_str()) {
        extra.push_str(&format!("，{c} {p:.2}"));
    }
    if let Some(a) = it["action"].as_str() {
        if !a.is_empty() {
            // 说法由库给（SIM 是"保号"、证件是"换证"），别再按类型写死
            extra.push_str(&format!("，{}：{a}", it["verb"].as_str().unwrap_or("续费")));
        }
    }
    format!("{when}（{due}）：{name}{extra}")
}

/// 发送渠道。**是枚举不是字符串**：分派是穷尽 `match`，加渠道漏改会编译失败；
/// 字符串版的 catch-all 会错发并可能 panic，而 `scheduler` 只接得住 `Err` 接不住
/// panic——unwind 带走整个后台任务，通知静默停止而 HTTP 服务一切正常。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Channel {
    Telegram,
    Email,
}

impl Channel {
    /// 落库与去重键里的写法，与 `notification_log.channel` 的历史取值一致。
    fn as_str(self) -> &'static str {
        match self {
            Channel::Telegram => "telegram",
            Channel::Email => "email",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "telegram" => Some(Channel::Telegram),
            "email" => Some(Channel::Email),
            _ => None, // 别的二进制写下的渠道（如将来的 discord），对本轮判断没有意义
        }
    }
}

#[derive(Debug)]
struct Pending {
    kind: String,
    item_id: Option<i64>,
    channel: Channel,
    threshold: Option<i64>,
    covered: Vec<i64>,
    due: String,
    subject: String,
    text: String,
}

/// 同一条通知失败 n 次后，再试之前至少等 `RETRY_WAIT_MINS[n-1]` 分钟；表用完就放弃。
/// 调度 15 分钟一轮，不退避的话配错的渠道会一直重试到那条的去重键变掉为止。
const RETRY_WAIT_MINS: &[f64] = &[30.0, 60.0, 120.0, 240.0];

/// 失败 `failures` 次、距上次失败 `mins_since` 分钟：这一轮该不该按住不发。
fn holding(failures: usize, mins_since: f64) -> bool {
    match failures.checked_sub(1) {
        None => false,
        Some(n) => RETRY_WAIT_MINS.get(n).is_none_or(|wait| mins_since < *wait),
    }
}

/// 去重键原样：摘要那半 `item_id` 与 threshold 都是 None。
type LogKey = (String, Option<i64>, String, Option<i64>, Channel);

/// 已成功发出的通知（含折叠时记下的 `covered` 行，同样 `ok=1`）与正在退避的失败键。
/// **一次查询载入**，不在决策循环里逐条 `EXISTS`——那是项数×阈值×渠道次查询，全发生在
/// 挡着所有 HTTP 请求的单连接锁里；载入也让决策成为纯函数。
#[derive(Default)]
struct SentLog {
    /// 逐项提醒只记每个 (kind, id, due, 渠道) 发过的最紧一档：阈值会改，按档精确去重的话
    /// 每加进一个更宽的值，已提醒过的条目（含逾期项）就会按它再发一遍。
    items: HashMap<(String, i64, String, Channel), i64>,
    digests: HashSet<(String, Channel)>,
    holds: HashSet<LogKey>,
}

impl SentLog {
    /// `since` 是本轮关心的最早日期。**不能图省事全表载入**：`ok=1` 行是永不清理的
    /// 去重记忆（保留策略只清陈年失败行），随部署时间一直长。
    fn load(conn: &Connection, since: &str) -> Result<Self> {
        let mut out = Self::default();
        let mut st = conn.prepare(
            "SELECT kind, item_id, due_date, threshold_days, channel
             FROM notification_log WHERE ok=1 AND due_date >= ?1",
        )?;
        let rows = st.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (kind, item_id, due, threshold, channel) = row?;
            let Some(ch) = Channel::from_str(&channel) else {
                continue;
            };
            // 摘要那半的 item_id 与 threshold 都是 NULL，两半分开存，键不会串味
            match (kind.as_str(), item_id, threshold) {
                ("digest", _, _) => {
                    out.digests.insert((due, ch));
                }
                (_, Some(id), Some(t)) => out.record_item(kind, id, due, t, ch),
                _ => {}
            }
        }
        // 失败行按去重键计数，距上次失败的分钟数由写它的同一只 SQLite 时钟算
        let mut st = conn.prepare(
            "SELECT kind, item_id, due_date, threshold_days, channel, count(*),
                    (julianday('now') - julianday(max(sent_at))) * 1440.0
             FROM notification_log WHERE ok=0 AND due_date >= ?1
             GROUP BY kind, item_id, due_date, threshold_days, channel",
        )?;
        let rows = st.query_map(params![since], |r| {
            let failures: i64 = r.get(5)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, String>(4)?,
                usize::try_from(failures).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(5, failures))?,
                r.get::<_, f64>(6)?,
            ))
        })?;
        for row in rows {
            let (kind, item_id, due, threshold, channel, failures, mins_since) = row?;
            let Some(ch) = Channel::from_str(&channel) else {
                continue;
            };
            if holding(failures, mins_since) {
                out.holds.insert((kind, item_id, due, threshold, ch));
            }
        }
        Ok(out)
    }

    fn record_item(&mut self, kind: String, id: i64, due: String, threshold: i64, ch: Channel) {
        let tightest = self.items.entry((kind, id, due, ch)).or_insert(threshold);
        *tightest = (*tightest).min(threshold);
    }

    /// 这一档还没被已发的提醒覆盖：只有比已发最紧档更紧的才算。
    fn owes(&self, kind: &str, id: i64, due: &str, threshold: i64, ch: Channel) -> bool {
        self.items
            .get(&(kind.to_string(), id, due.to_string(), ch))
            .is_none_or(|tightest| threshold < *tightest)
    }

    fn has_digest(&self, day: &str, ch: Channel) -> bool {
        self.digests.contains(&(day.to_string(), ch))
    }

    fn on_hold(&self, kind: &str, id: Option<i64>, due: &str, threshold: Option<i64>, ch: Channel) -> bool {
        self.holds
            .contains(&(kind.to_string(), id, due.to_string(), threshold, ch))
    }
}

/// 摘要时刻，恒为零填充的 `HH:MM`。到点判定是**字符串**比较，没零填充的 `"9:00"`
/// 会让 `"23:59" >= "9:00"` 为假、摘要永不触发且看不出异常；界面的 `<input type=time>`
/// 写不出这种值，但设置接口收任意字符串，所以在读出口补齐。
fn digest_at(conn: &Connection) -> rusqlite::Result<String> {
    Ok(normalize_hhmm(
        &db::get_setting(conn, "notify.digest_time")?.unwrap_or_default(),
    ))
}

fn normalize_hhmm(raw: &str) -> String {
    let mut parts = raw.trim().split(':');
    match (
        parts.next().and_then(|h| h.trim().parse::<u32>().ok()),
        parts.next().and_then(|m| m.trim().parse::<u32>().ok()),
    ) {
        (Some(h), Some(m)) if h < 24 && m < 60 => format!("{h:02}:{m:02}"),
        _ => settings::digest_time_default().into(),
    }
}

/// 载入去重记录的下界：取"今天"与本轮最早 due 的更早者。逾期项的记录在过去，
/// 从今天切起会把它们挡在外面——于是每轮都被判成"没发过"，天天重发。
fn load_since(today: &str, ups: &[Value]) -> String {
    ups.iter()
        .filter_map(|it| it["due"].as_str())
        .fold(today, |acc, d| if d < acc { d } else { acc })
        .to_string()
}

/// 上一轮在昨天、摘要时刻之前，这一轮已过午夜：昨天的摘要时刻夹在两轮之间，两边都判不到它。
/// 调度每 15 分钟一轮，摘要时刻设在 23:45 之后就可能日复一日落进这道缝。刚起的进程没有上一轮，
/// 不补昨天的（停机补发归逐项提醒管，摘要是「当天的全景」）。
fn late_digest_day(prev: Option<NaiveDateTime>, now: NaiveDateTime, digest_time: &str) -> Option<NaiveDate> {
    let prev = prev?;
    let day = prev.date();
    (now.date().pred_opt() == Some(day) && prev.format("%H:%M").to_string().as_str() < digest_time).then_some(day)
}

/// 一轮检查的全部输入：都是已经读好的数据，不碰数据库也不看时钟。
struct TickInput<'a> {
    now_hhmm: &'a str,
    today: &'a str,
    /// 夹在上一轮与这一轮之间、没赶上发的那天的摘要（`late_digest_day`）
    late_digest: Option<&'a str>,
    digest_time: &'a str,
    thresholds: &'a [i64],
    window: i64,
    channels: &'a [Channel],
    ups: &'a [Value],
    sent: &'a SentLog,
}

/// 决定这一轮要发什么。三条反直觉语义都在这里、各有单测钉着：① muted 不发逐项提醒
/// 但**仍进摘要**（定案：摘要＝时间线全景，别"顺手补齐"）；② 补发折叠成一条（只发
/// 最紧迫档，其余记 covered）；③ 逾期项只提醒一次（同一 due 下只有比已发最紧档更紧的档才算新提醒）。
fn plan(inp: &TickInput<'_>) -> Vec<Pending> {
    let mut out: Vec<Pending> = Vec::new();
    for &ch in inp.channels {
        for it in inp.ups {
            if it["muted"].as_bool().unwrap_or(false) {
                continue;
            }
            let days = it["days_left"].as_i64().unwrap_or(i64::MAX);
            let due = it["due"].as_str().unwrap_or("").to_string();
            let kind = it["kind"].as_str().unwrap_or("").to_string();
            let id = it["id"].as_i64().unwrap_or(0);
            let mut qualifying: Vec<i64> = inp
                .thresholds
                .iter()
                .copied()
                .filter(|t| days <= *t)
                .filter(|t| inp.sent.owes(&kind, id, &due, *t, ch))
                .collect();
            if qualifying.is_empty() {
                continue;
            }
            qualifying.sort_unstable();
            // 主档在退避就整条跳过，不拿更宽的档顶上：文案只看 days_left、两档一模一样，
            // 顶上去等于主档解禁后同一条提醒再发一遍
            if inp.sent.on_hold(&kind, Some(id), &due, Some(qualifying[0]), ch) {
                continue;
            }
            out.push(Pending {
                kind,
                item_id: Some(id),
                channel: ch,
                threshold: Some(qualifying[0]),
                covered: qualifying[1..].to_vec(),
                due,
                subject: format!("Kalends：{}", line(it)),
                text: format!("Kalends 提醒\n{}", line(it)),
            });
        }
        let today = (inp.now_hhmm >= inp.digest_time).then_some(inp.today);
        for day in [inp.late_digest, today].into_iter().flatten() {
            if inp.sent.has_digest(day, ch) || inp.sent.on_hold("digest", None, day, None, ch) {
                continue;
            }
            let due_items: Vec<&Value> = inp
                .ups
                .iter()
                .filter(|i| i["days_left"].as_i64().unwrap_or(i64::MAX) <= inp.window)
                .collect();
            if !due_items.is_empty() {
                let body = due_items
                    .iter()
                    .map(|i| format!("· {}", line(i)))
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push(Pending {
                    kind: "digest".into(),
                    item_id: None,
                    channel: ch,
                    threshold: None,
                    covered: Vec::new(),
                    due: day.to_string(),
                    subject: format!("Kalends 摘要：{} 项即将到期", due_items.len()),
                    text: format!("Kalends 摘要（{day}）\n{body}"),
                });
            }
        }
    }
    out
}

/// 检查一轮：读数据 → `plan` 决策 → 发送 → 落库。
/// 失败行是排障线索兼退避计数，30 天后清掉——清了等于把那条的重试预算归零。
/// `ok=1` 行是去重记忆，**永不按日期清**：清了它，逾期项每轮重发一遍。
pub fn prune_failed(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM notification_log WHERE ok=0 AND sent_at < datetime('now','-30 days')",
        [],
    )?)
}

/// `prev` 是上一轮成功检查的时刻（刚起的进程为 None）；返回这一轮的时刻，调度器留给下一轮。
pub async fn tick(db: &Db, prev: Option<NaiveDateTime>) -> Result<NaiveDateTime> {
    let now = chrono::Local::now().naive_local();
    let (pendings, tg, mail) = {
        let conn = db.lock().unwrap();
        // 渠道关着也要清：留下的失败行正是渠道坏掉那段时间攒的
        prune_failed(&conn)?;
        let tg = telegram_cfg(&conn)?;
        let mail = email_cfg(&conn)?;
        let mut channels: Vec<Channel> = Vec::new();
        if tg.is_some() {
            channels.push(Channel::Telegram);
        }
        if mail.is_some() {
            channels.push(Channel::Email);
        }
        if channels.is_empty() {
            return Ok(now);
        }
        let thresholds: Vec<i64> = db::get_setting(&conn, "notify.thresholds")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(settings::thresholds_default);
        let window: i64 = db::get_setting(&conn, "notify.window_days")?
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(settings::window_days_default);
        let digest_time = digest_at(&conn)?;
        let now_hhmm = now.format("%H:%M").to_string();
        let today = engine::today().to_string();
        let late = late_digest_day(prev, now, &digest_time).map(|d| d.to_string());
        let ups = engine::upcoming(&conn)?;

        // 补昨天的摘要要先知道它发过没有：去重记忆从那天读起
        let since = load_since(&today, &ups);
        let sent = SentLog::load(&conn, late.as_deref().filter(|d| *d < since.as_str()).unwrap_or(&since))?;

        let pendings = plan(&TickInput {
            now_hhmm: &now_hhmm,
            today: &today,
            late_digest: late.as_deref(),
            digest_time: &digest_time,
            thresholds: &thresholds,
            window,
            channels: &channels,
            ups: &ups,
            sent: &sent,
        });
        (pendings, tg, mail)
    };

    for p in pendings {
        // 渠道配置在决策之前就取好了，这里的 None 不可能发生；即便如此也别 unwrap——
        // 后台任务里的 panic 会静默掐掉整个调度循环，记一条失败日志便宜得多
        let res = match p.channel {
            Channel::Telegram => match &tg {
                Some(cfg) => send_telegram(cfg, &p.text).await,
                None => Err(anyhow!("telegram 渠道未配置")),
            },
            Channel::Email => match &mail {
                Some(cfg) => send_email(cfg, &p.subject, &p.text).await,
                None => Err(anyhow!("email 渠道未配置")),
            },
        };
        // 发一条落一条，不攒到整批发完：批发完再统一落库的话，中途被硬杀
        //（OOM / docker stop 到点）会让已发出的那几条没有记录，下一轮全部重发
        let (ok, err) = match &res {
            Ok(()) => (1i64, None),
            Err(e) => (0i64, Some(format!("{e:#}"))),
        };
        let channel = p.channel.as_str();
        if let Err(e) = &res {
            tracing::warn!("notify {channel} failed: {e:#}");
        }
        let conn = db.lock().unwrap();
        // 主行与它折叠掉的那几档是一件事：只落了主行就被硬杀，
        // 下一轮 plan 会发现那几档"没发过"，把一条已经折叠进去的提醒再发一遍
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO notification_log(kind,item_id,channel,threshold_days,due_date,ok,error)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![p.kind, p.item_id, channel, p.threshold, p.due, ok, err],
        )?;
        if ok == 1 {
            for t in p.covered {
                tx.execute(
                    "INSERT INTO notification_log(kind,item_id,channel,threshold_days,due_date,ok,error)
                     VALUES(?1,?2,?3,?4,?5,1,'covered')",
                    params![p.kind, p.item_id, channel, t, p.due],
                )?;
            }
        }
        tx.commit()?;
    }
    Ok(now)
}

pub async fn scheduler(db: Db) {
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    let mut prev = None;
    loop {
        // 自动续费先跑、且不受渠道开关管：同一轮的摘要读到的得是续过的日期，没配通知的人也照样续
        let renewed = crate::collections::auto_renew(&db.lock().unwrap(), engine::today());
        if let Err(e) = renewed {
            tracing::warn!("auto renew failed: {e:#}");
        }
        match tick(&db, prev).await {
            Ok(at) => prev = Some(at),
            Err(e) => tracing::warn!("notify tick failed: {e:#}"),
        }
        tokio::time::sleep(std::time::Duration::from_mins(15)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TH: [i64; 5] = [14, 7, 3, 1, 0];
    const TG: &[Channel] = &[Channel::Telegram];

    fn up(id: i64, days: i64, due: &str) -> Value {
        json!({ "kind": "subs", "id": id, "name": format!("条目{id}"), "due": due, "days_left": days })
    }

    fn muted(mut v: Value) -> Value {
        v["muted"] = json!(true);
        v
    }

    /// 摘要时刻设在午夜前一刻钟内：上一轮 23:48 还没到点、下一轮已过午夜，昨天的摘要两头都判不到。
    /// 夹在两轮之间就补发、按昨天记键；刚起的进程（没有上一轮）与当天就过了点的都不补。
    #[test]
    fn a_digest_time_that_falls_between_two_ticks_across_midnight_is_sent_late() {
        let at = |s: &str| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 8, 15).unwrap();
        assert_eq!(late_digest_day(Some(at("2026-08-15 23:48")), at("2026-08-16 00:03"), "23:50"), Some(d));
        assert_eq!(late_digest_day(None, at("2026-08-16 00:03"), "23:50"), None, "刚起的进程不补昨天");
        assert_eq!(late_digest_day(Some(at("2026-08-15 23:52")), at("2026-08-16 00:07"), "23:50"), None, "昨天已过点");
        assert_eq!(late_digest_day(Some(at("2026-08-15 23:30")), at("2026-08-15 23:45"), "23:50"), None, "还在同一天");
        assert_eq!(late_digest_day(Some(at("2026-08-13 23:48")), at("2026-08-16 00:03"), "23:50"), None, "隔了几天不补");

        let ups = [up(1, 3, "2026-08-19")];
        let tick = |sent: &SentLog| {
            plan(&TickInput {
                now_hhmm: "00:03",
                today: "2026-08-16",
                late_digest: Some("2026-08-15"),
                digest_time: "23:50",
                thresholds: &[],
                window: 14,
                channels: TG,
                ups: &ups,
                sent,
            })
        };
        let p = tick(&SentLog::default());
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].kind.as_str(), p[0].due.as_str()), ("digest", "2026-08-15"));
        let mut sent = SentLog::default();
        sent.digests.insert(("2026-08-15".into(), Channel::Telegram));
        assert!(tick(&sent).is_empty(), "已经发过的不再补");
    }

    /// 代理只认 reqwest 真会拦截的协议：`socks://` 这类会被收下却一条请求都不拦，还顺手关掉环境代理。
    /// 存量里的坏串在建连接时同样拒掉；Telegram 自己那栏留空就沿用出网代理。
    #[test]
    fn a_proxy_with_an_unknown_scheme_is_refused_instead_of_going_direct() {
        for ok in ["", "http://127.0.0.1:3128", "socks5://127.0.0.1:1080", "SOCKS5H://h:1", "https://u:p@h:8443"] {
            assert!(settings::proxy(ok).is_ok(), "{ok}");
        }
        for no in ["socks://127.0.0.1:1080", "sock5://h:1", "ftp://u:p@h:21", "htttp://h:1", "127.0.0.1:1080", "http://"] {
            assert!(settings::proxy(no).is_err(), "{no}");
            assert!(http_client(no).is_err(), "{no}");
        }
        let tg = |own: &str| {
            let raw = format!(r#"{{"enabled":true,"bot_token":"t","chat_id":"1","proxy":"{own}"}}"#);
            telegram_cfg_from(&raw, "socks5://10.0.0.5:1080").unwrap().proxy
        };
        assert_eq!(tg(""), "socks5://10.0.0.5:1080");
        assert_eq!(tg("http://10.0.0.6:3128"), "http://10.0.0.6:3128");
    }

    /// 邮件握手失败时 rustls 只给内部词（UnknownIssuer、InvalidContentType）：翻成用户能照着改的话，
    /// 原文仍留在原因链里；认不出的不硬翻。
    #[test]
    fn tls_failures_get_a_plain_reading() {
        // 原文照 rustls 0.23 的 Display：过期与域名不符走带上下文的变体，不再是裸的 Expired / NotValidForName
        let says = |raw: &str| tls_hint(raw).unwrap_or_default();
        assert!(says("Connection error: invalid peer certificate: UnknownIssuer").contains("公共根证书"));
        assert!(says("Connection error: received corrupt message of type InvalidContentType").contains("STARTTLS"));
        assert!(says("invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))").contains("CA 证书"));
        assert!(says("invalid peer certificate: Other(OtherError(CertDistrusted))").contains("撤销信任"));
        assert!(says("invalid peer certificate: certificate not valid for name \"smtp.example.com\"; certificate is only valid for mail.example.org").contains("域名"));
        assert!(says("invalid peer certificate: certificate expired: verification time 1790000000 (UNIX), but certificate is not valid after 1780000000 (10000000 seconds ago)").contains("过期"));
        assert_eq!(tls_hint("Connection error: Connection refused (os error 61)"), None);
        assert_eq!(tls_hint("permanent error (530): session Expired, log in again"), None, "不是证书错误");
    }

    /// 摘要时刻恒为 09:00、窗口 14 天。`now` 传 "08:00" 就只剩逐项提醒那一半，
    /// 断言 `len()` 时不用先把摘要摘出去。
    fn plan_at(
        now: &str,
        today: &str,
        ups: &[Value],
        sent: &SentLog,
        chs: &[Channel],
    ) -> Vec<Pending> {
        plan(&TickInput {
            now_hhmm: now,
            today,
            late_digest: None,
            digest_time: "09:00",
            thresholds: &TH,
            window: 14,
            channels: chs,
            ups,
            sent,
        })
    }

    /// 把「已经发过/已折叠」记进去。`covered` 行落库时同样是 `ok=1`，所以两者不分。
    fn mark(log: &mut SentLog, id: i64, due: &str, thresholds: &[i64], ch: Channel) {
        for t in thresholds {
            log.record_item("subs".into(), id, due.into(), *t, ch);
        }
    }

    // ── 阈值与折叠 ──────────────────────────────────────────────

    #[test]
    fn the_closest_threshold_is_sent_and_the_looser_ones_are_folded_in() {
        // 3 天后到期同时够格 14/7/3 三档：发最紧迫的那档，另两档记 covered
        let p = plan_at("08:00", "2026-08-15", &[up(1, 3, "2026-08-18")], &SentLog::default(), TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].threshold, Some(3));
        assert_eq!(p[0].covered, vec![7, 14]);
    }

    #[test]
    fn the_next_reminder_carries_only_the_newly_qualifying_threshold() {
        // 上一轮把 3/7/14 都记了，今天进 1 档：只剩它一个够格，covered 应当是空的
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-18", &[3, 7, 14], Channel::Telegram);
        let p = plan_at("08:00", "2026-08-17", &[up(1, 1, "2026-08-18")], &sent, TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].threshold, Some(1));
        assert!(p[0].covered.is_empty());
    }

    #[test]
    fn an_overdue_item_is_announced_once_not_every_day() {
        // days<0 满足所有档位，首轮一次发完记完
        let first = plan_at("08:00", "2026-08-15", &[up(1, -5, "2026-08-10")], &SentLog::default(), TG);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].threshold, Some(0));
        assert_eq!(first[0].covered, vec![1, 3, 7, 14]);

        // 次日：同一个 due，去重键没变，应当彻底安静——松一格就是每天按逾期项数刷屏
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-10", &TH, Channel::Telegram);
        assert!(plan_at("08:00", "2026-08-16", &[up(1, -6, "2026-08-10")], &sent, TG).is_empty());
    }

    fn plan_with(thresholds: &[i64], today: &str, ups: &[Value], sent: &SentLog) -> Vec<Pending> {
        plan(&TickInput {
            now_hhmm: "08:00",
            today,
            late_digest: None,
            digest_time: "09:00",
            thresholds,
            window: 14,
            channels: TG,
            ups,
            sent,
        })
    }

    /// 阈值改了、加进一个比已发档更宽的值：同一个 due 下发过的提醒不能再按新档发一遍。
    /// 逾期项尤其如此——每加一档，所有逾期项各重发一次。
    #[test]
    fn a_looser_threshold_added_later_does_not_repeat_a_reminder() {
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-10", &TH, Channel::Telegram);
        mark(&mut sent, 2, "2026-08-18", &[3, 7, 14], Channel::Telegram);
        let ups = [up(1, -5, "2026-08-10"), up(2, 3, "2026-08-18")];
        for th in [&[30, 14, 7, 3, 1, 0][..], &[14, 7, 5, 3, 2, 1, 0]] {
            let p = plan_with(th, "2026-08-15", &ups, &sent);
            assert!(p.is_empty(), "阈值 {th:?} 下重发了：{:?}", p.iter().map(|x| (x.item_id, x.threshold)).collect::<Vec<_>>());
        }
    }

    /// 反过来，比已发最紧档更紧的新档是一次正当的新提醒：剩 3 天、只发过 7 档时加进 3 档，要发。
    #[test]
    fn a_tighter_threshold_added_later_is_a_new_reminder() {
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-18", &[7, 14], Channel::Telegram);
        let p = plan_with(&[14, 7, 3], "2026-08-15", &[up(1, 3, "2026-08-18")], &sent);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].threshold, Some(3));
    }

    /// 只发过提前提醒、随后停机越过了到期日：恢复后欠的到期档要补一条（折叠成一条），
    /// 不能因为「这个 due 下发过」就整条跳过。
    #[test]
    fn downtime_past_the_due_date_still_owes_the_due_day_reminder() {
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-10", &[7, 14], Channel::Telegram);
        let p = plan_at("08:00", "2026-08-15", &[up(1, -5, "2026-08-10")], &sent, TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].threshold, Some(0));
        assert_eq!(p[0].covered, vec![1, 3]);
    }

    #[test]
    fn renewing_moves_the_due_date_so_reminders_start_over() {
        // 去重键含 due：续费推到下一期之后，同一个条目要能重新提醒
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-10", &TH, Channel::Telegram);
        let p = plan_at("08:00", "2026-08-16", &[up(1, 3, "2026-09-10")], &sent, TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].due, "2026-09-10");
    }

    #[test]
    fn an_empty_threshold_list_turns_per_item_reminders_off_but_not_the_digest() {
        // 只想要每日摘要是合法配置，不该被回落成默认档位
        let ups = [up(1, 3, "2026-08-18")];
        let p = plan(&TickInput {
            now_hhmm: "09:30",
            today: "2026-08-15",
            late_digest: None,
            digest_time: "09:00",
            thresholds: &[],
            window: 14,
            channels: TG,
            ups: &ups,
            sent: &SentLog::default(),
        });
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].kind, "digest");
    }

    // ── muted（定案，别"顺手补齐"）────────────────────────────────

    #[test]
    fn a_muted_item_gets_no_reminder_of_its_own() {
        let ups = [muted(up(1, 3, "2026-08-18"))];
        assert!(plan_at("08:00", "2026-08-15", &ups, &SentLog::default(), TG).is_empty());
    }

    #[test]
    fn a_muted_item_still_shows_up_in_the_digest() {
        // 摘要＝到期时间线的全景，muted 只管"不单独推送"。摘要那半**没有**跳过
        // muted 的分支——补上就是推翻定案。
        let ups = [muted(up(1, 3, "2026-08-18"))];
        let p = plan_at("09:30", "2026-08-15", &ups, &SentLog::default(), TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].kind, "digest");
        assert!(p[0].text.contains("条目1"), "{}", p[0].text);
    }

    // ── 每日摘要 ────────────────────────────────────────────────

    #[test]
    fn the_digest_waits_for_its_hour() {
        let ups = [up(1, 3, "2026-08-18")];
        let p = plan_at("08:59", "2026-08-15", &ups, &SentLog::default(), TG);
        assert!(p.iter().all(|x| x.kind != "digest"));
    }

    #[test]
    fn the_digest_goes_out_once_a_day() {
        let mut sent = SentLog::default();
        sent.digests.insert(("2026-08-15".into(), Channel::Telegram));
        let ups = [up(1, 3, "2026-08-18")];
        // 09:00 之后每 15 分钟醒一次，没有这道去重就是每刻钟一封
        let p = plan_at("23:59", "2026-08-15", &ups, &sent, TG);
        assert!(p.iter().all(|x| x.kind != "digest"));
    }

    #[test]
    fn nothing_in_the_window_means_no_empty_digest() {
        let ups = [up(1, 20, "2026-09-04")];
        assert!(plan_at("09:30", "2026-08-15", &ups, &SentLog::default(), TG).is_empty());
    }

    #[test]
    fn the_digest_window_reaches_back_over_overdue_items() {
        // 窗口判据是 days_left <= window，负数自然在内：逾期项提醒过一次之后，
        // 每日摘要是它唯一还会露面的地方
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-10", &TH, Channel::Telegram);
        let ups = [up(1, -5, "2026-08-10")];
        let p = plan_at("09:30", "2026-08-15", &ups, &sent, TG);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].kind, "digest");
        assert!(p[0].text.contains("已过期 5 天"), "{}", p[0].text);
    }

    #[test]
    fn the_dedup_window_starts_at_the_oldest_due_date_not_today() {
        // 逾期项的记录在过去，从今天切起会把它们挡在外面——那些项于是每轮都像"没发过"
        let ups = [up(1, -60, "2026-06-16"), up(2, 3, "2026-08-18")];
        assert_eq!(load_since("2026-08-15", &ups), "2026-06-16");
        // 没有条目、或全在未来时，摘要那半仍以今天记账，下界不能往后跑
        assert_eq!(load_since("2026-08-15", &[]), "2026-08-15");
        assert_eq!(load_since("2026-08-15", &[up(1, 3, "2026-08-18")]), "2026-08-15");
    }

    // ── 渠道 ────────────────────────────────────────────────────

    #[test]
    fn each_channel_is_decided_on_its_own() {
        let ups = [up(1, 3, "2026-08-18")];
        let both = &[Channel::Telegram, Channel::Email];
        let p = plan_at("08:00", "2026-08-15", &ups, &SentLog::default(), both);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].channel, Channel::Telegram);
        assert_eq!(p[1].channel, Channel::Email);
    }

    #[test]
    fn a_channel_that_already_got_it_is_skipped_while_the_other_still_gets_it() {
        // 去重键含渠道：Telegram 发成功、邮件那次失败（没写 ok=1），补的只能是邮件
        let mut sent = SentLog::default();
        mark(&mut sent, 1, "2026-08-18", &TH, Channel::Telegram);
        let ups = [up(1, 3, "2026-08-18")];
        let both = &[Channel::Telegram, Channel::Email];
        let p = plan_at("08:00", "2026-08-15", &ups, &sent, both);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].channel, Channel::Email);
    }

    // ── 失败重试：退避与上限 ────────────────────────────────────

    #[test]
    fn retries_wait_longer_each_time_and_give_up_after_the_table_runs_out() {
        assert!(holding(1, 29.0) && !holding(1, 31.0));
        assert!(holding(4, 239.0) && !holding(4, 241.0));
        assert!(holding(5, 1e9), "表用完就放弃，等多久都不再试");
        assert!(!holding(0, 0.0), "没失败过的键不该被按住");
    }

    #[test]
    fn a_held_reminder_is_skipped_outright_not_downgraded_to_a_looser_threshold() {
        // 3 天后到期够格 14/7/3 三档，主档 3 在退避：整条跳过。若拿 7 档顶上，
        // 3 档解禁后同一条提醒会再发一遍（文案只看 days_left，两档一字不差）
        let mut sent = SentLog::default();
        sent.holds.insert(("subs".into(), Some(1), "2026-08-18".into(), Some(3), TG[0]));
        let ups = [up(1, 3, "2026-08-18")];
        assert!(plan_at("08:00", "2026-08-15", &ups, &sent, TG).is_empty());
        // 摘要同理，键是 (digest, 今天)
        sent.holds.insert(("digest".into(), None, "2026-08-15".into(), None, TG[0]));
        assert!(plan_at("09:30", "2026-08-15", &ups, &sent, TG).is_empty());
        // 别的渠道不受牵连
        let p = plan_at("09:30", "2026-08-15", &ups, &sent, &[Channel::Email]);
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn holds_are_computed_from_the_failure_rows_by_dedup_key() {
        let conn = crate::db::fresh_in_memory().unwrap();
        let fail = |item: i64, age: &str| {
            conn.execute(
                "INSERT INTO notification_log(kind,item_id,channel,threshold_days,due_date,sent_at,ok,error)
                 VALUES('subs',?1,'telegram',3,'2026-08-18',datetime('now',?2),0,'x')",
                params![item, age],
            )
            .unwrap();
        };
        fail(1, "-5 minutes"); // 刚失败一次：按住
        fail(2, "-45 minutes"); // 失败一次、已过 30 分钟：放行
        for _ in 0..5 {
            fail(3, "-10 days"); // 五次失败：放弃，多久都不再试
        }
        let sent = SentLog::load(&conn, "2026-08-01").unwrap();
        let held = |id: i64| sent.on_hold("subs", Some(id), "2026-08-18", Some(3), Channel::Telegram);
        assert!(held(1) && !held(2) && held(3));
        assert!(!sent.on_hold("subs", Some(1), "2026-08-18", Some(7), Channel::Telegram), "键含阈值档");
    }

    // 到点判定是字符串比较，所以「9:00」这种没零填充的值会让摘要永不触发
    //（"09:00" >= "9:00" 与 "23:59" >= "9:00" 都是假），且界面上看不出异常。
    #[test]
    fn digest_time_is_zero_padded_or_falls_back() {
        assert_eq!(normalize_hhmm("09:00"), "09:00");
        assert_eq!(normalize_hhmm("9:00"), "09:00");
        assert_eq!(normalize_hhmm(" 7:5 "), "07:05");
        assert_eq!(normalize_hhmm("23:59"), "23:59");
        // 越界与写不成样子的一律回落到默认，不留下一个永不触发的值
        assert_eq!(normalize_hhmm("24:00"), "09:00");
        assert_eq!(normalize_hhmm("12:60"), "09:00");
        assert_eq!(normalize_hhmm("每天早上"), "09:00");
        assert_eq!(normalize_hhmm(""), "09:00");
        // 规范化过的值拿来做字符串比较，一天里任何时刻都能正确判定
        let at = normalize_hhmm("9:00");
        assert!("09:00" >= at.as_str());
        assert!("23:59" >= at.as_str());
        assert!("08:59" < at.as_str());
    }

    /// Telegram 的 4096 上限按字符计：条目一多摘要就会稳定超限，每轮重试每轮失败，
    /// 日志之外看不出任何异常。分片按行切、单行超限按字符硬切，拼回去要还原成原文。
    #[test]
    fn long_telegram_text_is_chunked_at_line_boundaries() {
        // 短文本原样一片
        assert_eq!(chunk_text("短消息", 100), vec!["短消息"]);
        assert_eq!(chunk_text("", 100), vec![""]);
        // 空行照算一行，落在片首也不能被吞
        assert_eq!(chunk_text("\nabc", 100), vec!["\nabc"]);
        assert_eq!(chunk_text("aaaa\n\nb", 4), vec!["aaaa", "\nb"]);
        // 写满一片后只剩空行：不能产出空片，Telegram 拒收空文本，整条投递跟着失败
        assert_eq!(chunk_text("aaaa\n", 4), vec!["aaaa"]);
        // 连同分隔符恰好等于上限的仍并成一片
        assert_eq!(chunk_text("aa\nb", 4), vec!["aa\nb"]);
        // 多行超限：按行拆片，每片不超限，拼回去还原
        let lines: Vec<String> = (0..40).map(|i| format!("· 条目{i}：三十天后到期")).collect();
        let text = lines.join("\n");
        let parts = chunk_text(&text, 100);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(p.chars().count() <= 100, "{} 字符的片没切：{p}", p.chars().count());
        }
        assert_eq!(parts.join("\n"), text, "拼回去对不上原文");
        // 单行超限：按字符硬切（不能按字节——中文按字节切会切碎字符或缩水限额）
        let long = "朔".repeat(250);
        let parts = chunk_text(&long, 100);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.chars().count() <= 100));
        assert_eq!(parts.concat(), long);
    }

    #[test]
    fn line_reads_naturally_for_each_tense() {
        let base = |days: i64| json!({ "days_left": days, "name": "Netflix", "due": "2026-08-01" });
        assert!(line(&base(3)).starts_with("3 天后到期"));
        assert!(line(&base(0)).starts_with("今天到期"));
        assert!(line(&base(-5)).starts_with("已过期 5 天"));
        // 会自动续的那期不用人动手，别说成「到期」
        let auto = |days: i64| json!({ "days_left": days, "name": "Netflix", "due": "2026-08-01", "auto": true });
        assert!(line(&auto(3)).starts_with("3 天后自动续费"));
        assert!(line(&auto(0)).starts_with("今天自动续费"));
    }

    #[test]
    fn line_uses_the_collection_verb_not_a_hardcoded_one() {
        // 泛化之前这里写死成「保号」，证件库的提醒会说"保号：换证材料"
        let it = json!({
            "days_left": 7, "name": "护照", "due": "2026-08-07",
            "verb": "换证", "action": "带旧证与照片",
        });
        assert!(line(&it).contains("换证：带旧证与照片"), "{}", line(&it));
        // 没给说法时回落到"续费"
        let noverb = json!({ "days_left": 7, "name": "x", "due": "2026-08-07", "action": "做点什么" });
        assert!(line(&noverb).contains("续费：做点什么"));
    }

    #[test]
    fn line_includes_price_only_when_both_parts_are_there() {
        let full = json!({ "days_left": 1, "name": "x", "due": "2026-08-01", "price": 15.5, "currency": "USD" });
        assert!(line(&full).contains("USD 15.50"));
        let half = json!({ "days_left": 1, "name": "x", "due": "2026-08-01", "price": 15.5 });
        assert!(!line(&half).contains("15.50"));
    }

    /// 保留策略走 tick 本体（渠道全关也要清）：过 30 天的 ok=0 清、没过的留；
    /// ok=1 是去重记忆，多老都不清——清了逾期项每轮重发。
    #[tokio::test]
    async fn a_tick_prunes_stale_failures_even_with_channels_off() {
        let conn = crate::db::fresh_in_memory().unwrap();
        let ins = |ok: i64, age: &str| {
            conn.execute(
                "INSERT INTO notification_log(kind,item_id,channel,threshold_days,due_date,sent_at,ok,error)
                 VALUES('subs',1,'telegram',7,'2026-01-01',datetime('now',?1),?2,'x')",
                params![age, ok],
            )
            .unwrap();
        };
        ins(0, "-40 days");
        ins(0, "-1 day");
        ins(1, "-400 days");
        let db: crate::Db = std::sync::Arc::new(std::sync::Mutex::new(conn));
        tick(&db, None).await.unwrap();
        let conn = db.lock().unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM notification_log"), 2);
        assert_eq!(count("SELECT count(*) FROM notification_log WHERE ok=0"), 1);
        assert_eq!(count("SELECT count(*) FROM notification_log WHERE ok=1"), 1);
    }

    /// 对端接受连接却一言不发（不给问候）时，发送要在时限内以失败收场，不能一直等下去。
    #[tokio::test]
    async fn an_smtp_peer_that_never_speaks_fails_within_the_budget() {
        // 只监听不 accept：内核照样完成握手，对端永远不会写出问候
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = EmailCfg {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            starttls: true,
            username: String::new(),
            password: String::new(),
            from: "a@example.com".into(),
            to: "b@example.com".into(),
        };
        let budget = std::time::Duration::from_millis(300);
        let sent = tokio::time::timeout(std::time::Duration::from_secs(5), send_email_within(&cfg, "s", "b", budget)).await;
        let err = sent.expect("5 秒还没返回：会话没有总截止").unwrap_err();
        assert!(err.to_string().contains("时限"), "{err}");
    }

    /// 发送失败的原因要只出现一次：它进「发送测试」的回包与发送记录，同一句读两遍像是两个错误。
    #[tokio::test]
    async fn an_smtp_failure_names_its_cause_once() {
        // 刚释放的回环端口：连接当场被拒，拿同一次拒绝的原文当期望值，不依赖各平台的 errno
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cause = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err().to_string();
        let cfg = EmailCfg {
            host: "127.0.0.1".into(),
            port,
            starttls: true,
            username: String::new(),
            password: String::new(),
            from: "a@example.com".into(),
            to: "b@example.com".into(),
        };
        let err = format!("{:#}", send_email(&cfg, "s", "b").await.unwrap_err());
        assert_eq!(err.matches(&cause).count(), 1, "{err}");
    }

    /// 旧条目的提醒还在路上时它被删了、同库新建了一条同 due 的：旧请求晚到落下的日志
    /// 不能让新条目被判成「已发过」——新条目照常要去发。
    #[tokio::test]
    async fn a_late_log_row_for_a_deleted_item_does_not_silence_its_successor() {
        let conn = crate::db::fresh_in_memory().unwrap();
        // 代理指向一个刚释放的回环端口：发送必败且不出网，落下的失败行就是「试过了」的证据
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        conn.execute(
            "INSERT INTO settings(key,value) VALUES('notify.telegram',?1)",
            [format!(r#"{{"enabled":true,"bot_token":"t","chat_id":"1","proxy":"http://127.0.0.1:{port}"}}"#)],
        )
        .unwrap();
        let coll = crate::db::collection_id(&conn, "subs");
        let due = (engine::today() + chrono::Days::new(3)).to_string();
        let item = |name: &str| json!({ "name": name, "status": "Active", "cycle": "monthly", "next_renewal": due });
        let old = crate::collections::insert_item(&conn, coll, &item("旧")).unwrap();
        conn.execute("DELETE FROM items WHERE id=?1", [old]).unwrap();
        let new = crate::collections::insert_item(&conn, coll, &item("新")).unwrap();
        conn.execute(
            "INSERT INTO notification_log(kind,item_id,channel,threshold_days,due_date,ok)
             VALUES('subs',?1,'telegram',3,?2,1)",
            params![old, due],
        )
        .unwrap();
        let db: crate::Db = std::sync::Arc::new(std::sync::Mutex::new(conn));
        tick(&db, None).await.unwrap();
        let conn = db.lock().unwrap();
        let tried: i64 = conn
            .query_row("SELECT count(*) FROM notification_log WHERE item_id=?1 AND ok=0", [new], |r| r.get(0))
            .unwrap();
        assert_eq!(tried, 1, "新条目没去发（旧 id {old}，新 id {new}）");
    }

    /// 渠道坏着时连跑三轮只能落一条失败行：第一次失败后进入退避，后两轮不再试。
    /// 没有退避的话每 15 分钟一轮都会重试，配错的渠道会一直试到天荒地老。
    #[tokio::test]
    async fn a_failing_delivery_backs_off_instead_of_retrying_every_tick() {
        let conn = crate::db::fresh_in_memory().unwrap();
        // 代理指向一个刚释放的回环端口：连接当场被拒，发送必败且不出网
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        conn.execute(
            "INSERT INTO settings(key,value) VALUES('notify.telegram',?1)",
            [format!(r#"{{"enabled":true,"bot_token":"t","chat_id":"1","proxy":"http://127.0.0.1:{port}"}}"#)],
        )
        .unwrap();
        let coll = crate::db::collection_id(&conn, "subs");
        let due = (engine::today() + chrono::Days::new(3)).to_string();
        crate::collections::insert_item(
            &conn,
            coll,
            &json!({ "name": "x", "status": "Active", "cycle": "monthly", "next_renewal": due }),
        )
        .unwrap();
        let db: crate::Db = std::sync::Arc::new(std::sync::Mutex::new(conn));
        for _ in 0..3 {
            tick(&db, None).await.unwrap();
        }
        let conn = db.lock().unwrap();
        let failures: i64 = conn
            .query_row("SELECT count(*) FROM notification_log WHERE kind='subs' AND ok=0", [], |r| r.get(0))
            .unwrap();
        assert_eq!(failures, 1, "三轮里只有第一轮该真的去发");
    }
}
