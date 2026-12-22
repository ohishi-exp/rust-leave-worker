//! 毎朝の突き合わせ (worker の `#[event(scheduled)]` から呼ぶ。本番だけ — staging には一番星の binding が無い)。
//!
//! 有効な tenant ([`pg::enabled_tenants`]) ごとに:
//! 1. 一番星の社員を tenant の `dept_codes` で絞る。休暇は窓 ([`window`] = [`ALERTS_FROM`] 〜 今日 − 1 日) を 1 回だけ取り、乗務員で絞って正規化する
//!    紐づけたときに保存した一番星の行 (`leave_link_rows`、日が窓の中のもの) を今の行と比べ、消えた・変わった行を持つ
//!    ページの紐づけを外す (`reconcile::stale_pages`。乗務員が部門から外れた行は比べない。一番星の取得に失敗した回は
//!    ここまで来ないので外さない)。外した件数は通知の 1 通目に載せる
//! 2. 紐づけ済みの期間を同じ窓で日ごとに展開し、労災の期間はそのあと一番星の労災が続く日へ延ばす
//!    (`reconcile::rousai_extension`。保存しない。祝日が取れなければ日曜だけ飛ばし、ログに `holidays_unavailable`)
//! 3. (乗務員, 日, 区分) の差を取る (`今日 − grace_days` より後の日は待つ)
//! 4. `leave_alerts` に書き、窓の中で今回ずれていない未解決の行を解決にする
//! 5. 未解消 (未解決かつ窓の中) の警告を、通知済みかを問わず毎朝全部、乗務員ごとにまとめて LINE WORKS (グループか個人)
//!    へ送り、送れた分に最後に送った時刻を付ける (宛先が無い・個人の宛先が無効なら送らない。翌朝また送る)。
//!    未解消が 0 件の朝も「ずれはありません」を 1 通送る (届かない朝を障害と見分けるため。日曜・祝日は送らない)
//! 6. 有給の法定付与を全乗務員ぶん足す (在る付与日は飛ばす)
//!
//! 1 tenant の失敗で他の tenant を止めない。結果は 1 行のログ (tenant は順番の番号で出し、識別子・氏名は出さない。
//! 表に無い品名N の語は出してよい)。

use std::collections::{BTreeMap, BTreeSet};

use alc_worker_db::PgClient;
use chrono::{Datelike, Duration, NaiveDate, Weekday};
use futures_util::future::BoxFuture;
use uuid::Uuid;

use crate::grants::statutory;
use crate::holidays::{self, HolidaysApi};
use crate::ichiban::{IchibanApi, EMPLOYEES_PATH};
use crate::pg;
use crate::reconcile::{
    days_paths, diff, expand_periods, extension_span, messages, parse_employees, push_days,
    read_day_rows, rousai_extension, stale_pages, IchibanDays, DAYS_MAX_SPAN,
};

/// 窓の始め (この日より前の漏れは数えない)
pub const ALERTS_FROM: NaiveDate = NaiveDate::from_ymd_opt(2026, 8, 1).expect("ALERTS_FROM");

/// 窓の長さの上限 (日)。一番星の休暇の口は 1 回 92 日まで・Service Binding の呼び出しは 1 リクエスト 32 回までなので、
/// 社員の口 1 回と休暇の口 30 回に収める (約 7.5 年。超えたら窓の始めを切り上げる)
pub const WINDOW_MAX_DAYS: i64 = DAYS_MAX_SPAN * 30;

/// 突き合わせの窓 ([`ALERTS_FROM`] 〜 今日 − 1 日。[`WINDOW_MAX_DAYS`] を超えたら始めを切り上げる。始めが終わりより後なら
/// 空の窓)。毎朝の照合・解除と未解消の一覧 (`GET /api/leave/alerts`) が同じこれを使う
pub fn window(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let to = today - Duration::days(1);
    (
        ALERTS_FROM.max(to - Duration::days(WINDOW_MAX_DAYS - 1)),
        to,
    )
}

/// auth-worker の内部 proxy 経由の LINE WORKS 送信の口 (host は名目。path が `/alc-internal-proxy/` で始まる必要がある。
/// nuxt-dtako-admin の dtako-scraper-relay の `lineworks-notify.ts` と同じ規約)
pub const LINEWORKS_SEND_URL: &str =
    "https://auth-worker.internal/alc-internal-proxy/api/internal/lineworks/send";

/// alc-lineworks (Service Binding `ALC_LINEWORKS`) の tenant 付きの送信の口 (host は名目)。トークルーム宛はここへ
/// `X-Tenant-ID` 付きで送る (`/send` は tenant を持たず、alc-lineworks が tenant をまたぐ関数でトークルームを引くため)
pub const LINEWORKS_MESSAGES_URL: &str = "https://alc-lineworks/api/internal/lineworks/messages";

/// 警告の宛先 (`leave_settings` のグループか個人のどちらか 1 つ)
#[derive(Debug, Clone, PartialEq)]
pub enum NotifyTarget {
    /// トークルーム: この tenant の中で引いた LINE WORKS の channelId と、そのトークルームに居る bot
    /// (`lineworks_channels.bot_config_id`)。alc-lineworks の `/messages` へ `X-Tenant-ID` 付きで送る
    Channel {
        tenant: Uuid,
        channel_id: String,
        bot: Uuid,
    },
    /// `notify_recipients.id` (LINE WORKS の有効な行) と、その送信に使う bot (`bot_configs.id`)。
    /// bot が `None` なら送信側の既定 (設定が無い従来の形)。tenant に bot が複数あるとき、bot を指定しないと
    /// 別用途の bot から届くので、設定した bot が使えないときは宛先にせず送らない (`pg::notify_target`)
    Recipient { id: Uuid, bot: Option<Uuid> },
}

impl alc_worker_db::TxOutput for NotifyTarget {}

/// 送信の本文。トークルームは alc-lineworks の `/messages` の形 (`{"bot_config_id", "to": {"channel_id"}, "content": {"type": "text", "text"}}`)、
/// 個人は `/send` の形 (`{"recipient_id": "<id>", "text": "..."}`。bot があれば `"bot_config_id"` も載せる)
pub fn send_body(target: &NotifyTarget, text: &str) -> String {
    match target {
        NotifyTarget::Channel {
            channel_id, bot, ..
        } => serde_json::json!({
            "bot_config_id": bot,
            "to": { "channel_id": channel_id },
            "content": { "type": "text", "text": text },
        }),
        NotifyTarget::Recipient { id, bot: None } => {
            serde_json::json!({ "recipient_id": id, "text": text })
        }
        NotifyTarget::Recipient { id, bot: Some(bot) } => {
            serde_json::json!({ "recipient_id": id, "bot_config_id": bot, "text": text })
        }
    }
    .to_string()
}

/// 送信の失敗 (中身は持たない — 応答の本文やチャネルの識別子をログに出さない)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NotifyError(pub &'static str);

/// LINE WORKS のトークルームか個人へ 1 通送る (worker では auth-worker の Service Binding)
pub trait Notifier: Send + Sync {
    /// 送れる環境か (binding か secret が無い環境は `false`)。cron は見ない (送れなければ警告が残るだけ)。
    /// テスト送信の口が「送信に失敗した」(502) と「送れない環境」(503) を分けるのに使う
    fn available(&self) -> bool {
        true
    }

    fn send<'a>(
        &'a self,
        target: NotifyTarget,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), NotifyError>>;
}

/// tenant 1 つの結果
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TenantResult {
    pub mismatches: usize,
    pub upserted: u64,
    pub resolved: u64,
    pub pending: usize,
    pub sent_messages: usize,
    pub notified: u64,
    pub grants: u64,
    /// 一番星の行が消えた・変わったので紐づけを外したページの数
    pub unlinked: u64,
    /// 労災の延長に使う祝日が取れなかった (日曜だけ飛ばした)
    pub holidays_unavailable: bool,
    /// 失敗した段 (途中で止まった)
    pub failed: Option<String>,
}

/// cron 全体の結果
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub tenants: Vec<TenantResult>,
    pub unknown: BTreeMap<String, usize>,
    /// tenant に入る前に止まった段 (一覧・一番星)
    pub failed: Option<String>,
    /// 日曜・祝日の朝 (突き合わせはしたが通知は送っていない)
    pub quiet: bool,
}

impl Summary {
    /// 1 行のログ
    pub fn line(&self) -> String {
        let tenants: Vec<String> = self
            .tenants
            .iter()
            .enumerate()
            .map(|(i, t)| match &t.failed {
                Some(stage) => format!("#{} failed={stage}", i + 1),
                None => format!(
                    "#{} unlinked={} mismatches={} upserted={} resolved={} pending={} sent={} notified={} grants={}{}",
                    i + 1,
                    t.unlinked,
                    t.mismatches,
                    t.upserted,
                    t.resolved,
                    t.pending,
                    t.sent_messages,
                    t.notified,
                    t.grants,
                    if t.holidays_unavailable {
                        format!(" {}", holidays::UNAVAILABLE)
                    } else {
                        String::new()
                    }
                ),
            })
            .collect();
        let unknown: Vec<String> = self
            .unknown
            .iter()
            .map(|(w, n)| format!("{w:?}x{n}"))
            .collect();
        format!(
            "cron: tenants={} [{}] unknown_items={} [{}]{}{}",
            self.tenants.len(),
            tenants.join("; "),
            self.unknown.values().sum::<usize>(),
            unknown.join(", "),
            if self.quiet { " quiet_day" } else { "" },
            self.failed
                .as_ref()
                .map(|f| format!(" failed={f}"))
                .unwrap_or_default()
        )
    }
}

fn db_stage(stage: &str, e: &tokio_postgres::Error) -> String {
    format!("{stage}:{}", alc_worker_db::kind(e))
}

async fn get_ok(api: &dyn IchibanApi, path: &str) -> Result<Vec<u8>, String> {
    match api.get(path).await {
        Ok(r) if (200..300).contains(&r.status) => Ok(r.body),
        Ok(r) => Err(format!("ichiban_status:{}", r.status)),
        Err(_) => Err("ichiban_unavailable".into()),
    }
}

/// 一番星の社員と休暇の本文 (全 tenant で 1 回だけ取る)
async fn fetch_ichiban(
    api: &dyn IchibanApi,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let employees = get_ok(api, EMPLOYEES_PATH).await?;
    let mut days = Vec::new();
    for path in days_paths(from, to) {
        days.push(get_ok(api, &path).await?);
    }
    Ok((employees, days))
}

/// 1 回分を流す。`today` は日本時間の今日
pub async fn run(
    pg: &mut PgClient,
    ichiban: &dyn IchibanApi,
    holidays: &dyn HolidaysApi,
    notifier: &dyn Notifier,
    today: NaiveDate,
) -> Summary {
    let mut summary = Summary::default();
    let tenants = match pg::enabled_tenants(pg).await {
        Ok(t) => t,
        Err(e) => {
            summary.failed = Some(db_stage("enabled_tenants", &e));
            return summary;
        }
    };
    if tenants.is_empty() {
        return summary;
    }
    let (from, to) = window(today);
    summary.quiet = quiet_day(holidays, today).await;
    let (employees_body, day_bodies) = match fetch_ichiban(ichiban, from, to).await {
        Ok(b) => b,
        Err(stage) => {
            summary.failed = Some(stage);
            return summary;
        }
    };
    for t in tenants {
        let mut result = TenantResult::default();
        if let Err(stage) = run_tenant(
            pg,
            holidays,
            notifier,
            &t,
            &employees_body,
            &day_bodies,
            (from, to, today),
            summary.quiet,
            &mut result,
            &mut summary.unknown,
        )
        .await
        {
            result.failed = Some(stage);
        }
        summary.tenants.push(result);
    }
    summary
}

/// 通知を送らない朝 (日曜か祝日)。祝日が取れなければ日曜だけを休みにする (送らないより送る方へ倒す)
async fn quiet_day(holidays: &dyn HolidaysApi, today: NaiveDate) -> bool {
    today.weekday() == Weekday::Sun
        || holidays::load(holidays, today, today)
            .await
            .0
            .contains(&today)
}

#[allow(clippy::too_many_arguments)]
async fn run_tenant(
    pg: &mut PgClient,
    holidays: &dyn HolidaysApi,
    notifier: &dyn Notifier,
    t: &pg::EnabledTenant,
    employees_body: &[u8],
    day_bodies: &[Vec<u8>],
    (from, to, today): (NaiveDate, NaiveDate, NaiveDate),
    quiet: bool,
    result: &mut TenantResult,
    unknown: &mut BTreeMap<String, usize>,
) -> Result<(), String> {
    let employees = parse_employees(employees_body, &t.dept_codes).map_err(str::to_owned)?;
    let codes: BTreeSet<String> = employees.iter().map(|e| e.employee_code.clone()).collect();
    // 本文は 1 回だけ読み、正規化した日 (突き合わせ) と生の行 (紐づけの比べ) の両方に使う
    let mut rows = Vec::new();
    for body in day_bodies {
        rows.extend(read_day_rows(body, &codes).map_err(str::to_owned)?);
    }
    let mut days = IchibanDays::default();
    push_days(&rows, &mut days);
    for (w, n) in &days.unknown {
        *unknown.entry(w.clone()).or_default() += n;
    }
    // 一番星の行が消えた・変わったページの紐づけを外す (1 ページ 1 transaction)。外したページは下の突き合わせに入らない
    let saved = pg::link_rows(pg, t.tenant_id, from, to)
        .await
        .map_err(|e| db_stage("link_rows", &e))?;
    for page in stale_pages(&saved, &rows, &codes) {
        result.unlinked += pg::unlink_page(pg, t.tenant_id, page)
            .await
            .map_err(|e| db_stage("unlink_page", &e))?;
    }
    let periods = pg::linked_periods(pg, t.tenant_id, None, from, to)
        .await
        .map_err(|e| db_stage("linked_periods", &e))?;
    // 労災の期間は一番星の労災が続く日へ延ばす (延ばした日は漏れにならない。祝日は労災の期間があるときだけ取る)
    let holiday_days = match extension_span(&periods, from, to) {
        Some((a, b)) => {
            let (days, unavailable) = holidays::load(holidays, a, b).await;
            result.holidays_unavailable = unavailable;
            days
        }
        None => BTreeSet::new(),
    };
    let mut pdf = expand_periods(&periods, from, to);
    pdf.extend(rousai_extension(
        &days.rows,
        &periods,
        &holiday_days,
        from,
        to,
    ));
    // 自 tenant の部門から外れた乗務員の紐づけは比べない (一番星の側に行が無く、pdf_only が出続けるため)
    pdf.retain(|p| codes.contains(&p.employee_cd));
    let cutoff = today - Duration::days(i64::from(t.grace_days));
    let mismatches = diff(&days.rows, &pdf, cutoff);
    result.mismatches = mismatches.len();
    let (upserted, resolved, pending) = pg::record_alerts(pg, t.tenant_id, mismatches, from, to)
        .await
        .map_err(|e| db_stage("record_alerts", &e))?;
    result.upserted = upserted;
    result.resolved = resolved;
    result.pending = pending.len();
    // 日曜・祝日の朝は送らない (毎朝、未解消を全部送るので、次の平日の朝にまとめて届く)
    let target = if quiet {
        None
    } else {
        pg::notify_target(pg, t.tenant_id)
            .await
            .map_err(|e| db_stage("notify_target", &e))?
    };
    if let Some(target) = target {
        let names: BTreeMap<String, String> = employees
            .iter()
            .filter_map(|e| Some((e.employee_code.clone(), e.employee_name.clone()?)))
            .collect();
        let mut sent = Vec::new();
        for m in messages(&pending, &names, result.unlinked) {
            if notifier.send(target.clone(), &m.text).await.is_ok() {
                result.sent_messages += 1;
                sent.extend(m.alerts.iter().map(|&i| pending[i].id));
            }
        }
        if !sent.is_empty() {
            result.notified = pg::mark_notified(pg, t.tenant_id, sent)
                .await
                .map_err(|e| db_stage("mark_notified", &e))?;
        }
    }
    let grants: Vec<_> = employees
        .iter()
        .flat_map(|e| {
            e.hire_date
                .map(|h| statutory(h, e.retire_date, today))
                .unwrap_or_default()
                .into_iter()
                .map(|g| (e.employee_code.clone(), g))
        })
        .collect();
    result.grants = pg::insert_auto_grants(pg, t.tenant_id, grants)
        .await
        .map_err(|e| db_stage("auto_grants", &e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_line_has_no_identifiers() {
        let s = Summary {
            tenants: vec![
                TenantResult {
                    mismatches: 2,
                    upserted: 2,
                    pending: 2,
                    sent_messages: 1,
                    notified: 2,
                    grants: 3,
                    unlinked: 1,
                    ..Default::default()
                },
                TenantResult {
                    failed: Some("record_alerts:08006".into()),
                    ..Default::default()
                },
            ],
            unknown: BTreeMap::from([("謎".to_owned(), 2)]),
            failed: None,
            quiet: false,
        };
        assert_eq!(s.line(), "cron: tenants=2 [#1 unlinked=1 mismatches=2 upserted=2 resolved=0 pending=2 sent=1 notified=2 grants=3; #2 failed=record_alerts:08006] unknown_items=2 [\"謎\"x2]");
        let f = Summary {
            failed: Some("ichiban_unavailable".into()),
            ..Default::default()
        };
        assert_eq!(
            f.line(),
            "cron: tenants=0 [] unknown_items=0 [] failed=ichiban_unavailable"
        );
        let q = Summary {
            quiet: true,
            ..Default::default()
        };
        assert_eq!(q.line(), "cron: tenants=0 [] unknown_items=0 [] quiet_day");
    }

    #[test]
    fn window_is_from_alerts_from_to_yesterday() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        assert_eq!(window(d("2026-10-10")), (d("2026-08-01"), d("2026-10-09")));
        // 始めが終わりより後なら空の窓 (一番星は呼ばない)
        assert_eq!(window(d("2026-08-01")), (d("2026-08-01"), d("2026-07-31")));
        assert!(days_paths(d("2026-08-01"), d("2026-07-31")).is_empty());
        // 92 × 30 日を超えたら始めを切り上げる (休暇の口は 30 回まで)
        let (from, to) = window(d("2040-01-01"));
        assert_eq!((to - from).num_days() + 1, WINDOW_MAX_DAYS);
        assert_eq!(days_paths(from, to).len(), 30);
    }

    #[test]
    fn send_body_shape() {
        let body: serde_json::Value = serde_json::from_str(&send_body(
            &NotifyTarget::Channel {
                tenant: Uuid::from_u128(9),
                channel_id: "ch-1".to_owned(),
                bot: Uuid::from_u128(1),
            },
            "あ\n\"い\"",
        ))
        .unwrap();
        // tenant は本文に載せない (`X-Tenant-ID` で渡す)
        assert_eq!(
            body,
            serde_json::json!({
                "bot_config_id": Uuid::from_u128(1).to_string(),
                "to": {"channel_id": "ch-1"},
                "content": {"type": "text", "text": "あ\n\"い\""}
            })
        );
    }

    #[test]
    fn send_body_recipient_shape() {
        let body: serde_json::Value = serde_json::from_str(&send_body(
            &NotifyTarget::Recipient {
                id: Uuid::from_u128(2),
                bot: None,
            },
            "う",
        ))
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({"recipient_id": Uuid::from_u128(2).to_string(), "text": "う"})
        );
    }

    #[test]
    fn send_body_recipient_with_bot_shape() {
        let body: serde_json::Value = serde_json::from_str(&send_body(
            &NotifyTarget::Recipient {
                id: Uuid::from_u128(2),
                bot: Some(Uuid::from_u128(3)),
            },
            "え",
        ))
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "recipient_id": Uuid::from_u128(2).to_string(),
                "bot_config_id": Uuid::from_u128(3).to_string(),
                "text": "え"
            })
        );
    }
}
