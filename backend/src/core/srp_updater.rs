use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rocket::futures::stream::{self, StreamExt, TryStreamExt};

use crate::config::Config;
use crate::core::esi::{ESIClient, ESIError, Page};
use crate::core::srp::{self, connection, database_error, Applied, SharedSrpState, WalletRead};

/// The journal is cached by ESI for an hour and contracts for five minutes, so checking more often
/// than this gains nothing
const INTERVAL: Duration = Duration::from_secs(300);
/// Contract pages read at the same time: a busy corp's list is long, and has to fit in TIMEOUT
const PAGES_AT_ONCE: usize = 5;
/// For each SeAT or ESI step of a check; see `within`
const TIMEOUT: Duration = Duration::from_secs(120);

/// Checks every wallet division a waitlist uses every INTERVAL, or straight away when asked
/// (`Shared::check_now`, after a connect), reading through the first connected account of the corp
/// that works. Each check is fed the loosest rule of the waitlists on its division; the status
/// route applies each waitlist's own. Checks run one at a time, in this one task: SeAT may rotate
/// the refresh token on every use, so two at once would leave one holding a revoked token. For the
/// same reason only one backend process may run it.
pub struct SrpUpdater {
    esi_client: ESIClient,
    db: Arc<crate::DB>,
    state: SharedSrpState,
}

impl SrpUpdater {
    pub fn new(db: Arc<crate::DB>, config: Config, state: SharedSrpState) -> SrpUpdater {
        SrpUpdater {
            esi_client: ESIClient::new(
                db.clone(),
                config.esi.client_id.clone(),
                config.esi.client_secret.clone(),
            ),
            db,
            state,
        }
    }

    pub fn start(self) {
        tokio::spawn(Arc::new(self).run());
    }

    async fn run(self: Arc<Self>) {
        loop {
            let checks = srp::waitlists::checks(&self.db).await.unwrap_or_else(|e| {
                database_error(e);
                Vec::new()
            });
            for (corporation_id, division, rule) in checks
                .into_iter()
                .map(|c| (c.corporation_id, c.division, c.rule))
            {
                // In its own task, so a panic (the SeAT token parsing unwraps) costs one check,
                // not the updater
                let updater = self.clone();
                if let Err(e) =
                    tokio::spawn(async move { updater.check(corporation_id, division, rule).await })
                        .await
                {
                    error!(
                        "SRP check of corp {} division {} crashed: {}",
                        corporation_id, division, e
                    );
                    self.state
                        .write()
                        .corp_mut(corporation_id, division)
                        .last_error = Some(
                        "The SRP check crashed; the server log has the details. It tries again \
                        in a few minutes."
                            .to_string(),
                    );
                }
            }
            self.state.wait(INTERVAL).await;
        }
    }

    /// Reads one corp's wallet division and records the result
    async fn check(self: Arc<Self>, corporation_id: i64, division: i32, rule: srp::Rule) {
        // The generation before the wallet: a wallet replaced or removed after this read bumps
        // it, so the result is thrown away rather than published for a wallet that's gone
        let generation = self.state.read().generation(corporation_id);
        let wallets = match connection::for_corporation(&self.db, corporation_id).await {
            Ok(wallets) => wallets,
            Err(e) => {
                database_error(e);
                return;
            }
        };

        // Another account of this corp can read the same wallet if one token has gone bad, so
        // try them in order (newest connection first) instead of letting one bad account stop
        // the corp
        let mut read = None;
        let mut last_error = None;
        for wallet in wallets {
            // In its own task: the SeAT token parsing unwraps, and one panic must not stop the
            // other accounts, nor leave a rotated token unrecorded for them
            let updater = self.clone();
            let character_id = wallet.character_id;
            let outcome = tokio::spawn(async move {
                fetch(&updater.esi_client, &updater.db, &wallet, rule).await
            })
            .await;
            match outcome {
                Ok(Ok(result)) => {
                    read = Some(result);
                    break;
                }
                Ok(Err(message)) => {
                    info!(
                        "SRP check of corp {} division {} through character {} failed: {}",
                        corporation_id, division, character_id, message
                    );
                    last_error = Some(message);
                }
                Err(e) => {
                    error!(
                        "SRP check of corp {} division {} through character {} crashed: {}",
                        corporation_id, division, character_id, e
                    );
                    last_error = Some(
                        "The SRP check crashed; the server log has the details. It tries again \
                        in a few minutes."
                            .to_string(),
                    );
                }
            }
        }
        let Some(result) = read.map(Ok).or(last_error.map(Err)) else {
            return;
        };
        let now = chrono::Utc::now().timestamp();

        let message = result.as_ref().err().cloned();
        let applied = self
            .state
            .write()
            .apply(corporation_id, division, generation, result, now);
        match applied {
            Applied::Failed => warn!(
                "SRP check of corp {} division {} failed: {}",
                corporation_id,
                division,
                message.unwrap_or_default()
            ),
            Applied::Recovered => info!(
                "SRP check of corp {} division {} working again",
                corporation_id, division
            ),
            Applied::Discarded => info!(
                "SRP check of corp {} division {} discarded: its wallet was connected or \
                disconnected meanwhile",
                corporation_id, division
            ),
            Applied::Updated => {}
        }
    }
}

async fn get_page<T: serde::de::DeserializeOwned>(
    esi: &ESIClient,
    path: &str,
    token: &str,
    what: &str,
    page: i32,
) -> Result<Page<Vec<T>>, String> {
    esi.get_page(path, token, page)
        .await
        .map_err(|e| describe_esi_error(what, e))
}

/// Joins the pages of a newest-first list, one at a time, until the last or until `done` says a
/// page is enough. The newest entries are on the first page, so its age is the list's age.
async fn pages_until<T, F>(
    get: impl Fn(i32) -> F,
    done: impl Fn(&[T]) -> bool,
) -> Result<Page<Vec<T>>, String>
where
    F: Future<Output = Result<Page<Vec<T>>, String>>,
{
    let mut list = get(1).await?;
    let mut enough = done(&list.body);
    let mut page = 1;
    while !enough && page < list.pages {
        page += 1;
        let next = get(page).await?.body;
        enough = done(&next);
        list.body.extend(next);
    }
    Ok(list)
}

/// Joins every page of a list in no known order, PAGES_AT_ONCE at a time. Any page may hold the
/// newest entries, so the list is as old as its oldest page.
async fn all_pages<T, F>(get: impl Fn(i32) -> F) -> Result<Page<Vec<T>>, String>
where
    F: Future<Output = Result<Page<Vec<T>>, String>>,
{
    let mut list = get(1).await?;
    let rest: Vec<_> = stream::iter(2..=list.pages)
        .map(get)
        .buffered(PAGES_AT_ONCE)
        .try_collect()
        .await?;
    for next in rest {
        list.last_modified = srp::older(list.last_modified, next.last_modified);
        list.body.extend(next.body);
    }
    Ok(list)
}

async fn fetch(
    esi: &ESIClient,
    db: &crate::DB,
    conn: &connection::Connection,
    rule: srp::Rule,
) -> Result<WalletRead, String> {
    // Not inside `within`: SeAT may rotate the refresh token in this response, and cancelling the
    // future after SeAT issued a new one drops it, revoking the only working token. A hung exchange
    // therefore waits, but the steps that read ESI stay timed.
    let (seat_token, new_refresh_token) = esi
        .refresh_seat_login(&conn.refresh_token)
        .await
        .map_err(describe_token_error)?;
    if let Some(new_refresh_token) = new_refresh_token {
        store_refresh_token(db, conn, &new_refresh_token).await?;
    }
    within(read_wallet(esi, conn, &seat_token, rule)).await
}

/// Runs `step` with TIMEOUT: the HTTP client has none of its own, and a check that never finishes
/// would stop every later one
async fn within<T>(
    step: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(TIMEOUT, step)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
            "SeAT or ESI took over {} seconds to answer. Usually temporary; the next check runs \
            in a few minutes.",
            TIMEOUT.as_secs()
        ))
        })
}

/// Stores SeAT's replacement refresh token before anything else can fail: if SeAT rotated it, this
/// is the only working copy. Outside any timeout, and tried twice, for the same reason. If the
/// wallet was reconnected meanwhile this replaces nothing, and the check's result is thrown away.
async fn store_refresh_token(
    db: &crate::DB,
    conn: &connection::Connection,
    new: &str,
) -> Result<(), String> {
    let store =
        || connection::update_refresh_token(db, conn.character_id, &conn.refresh_token, new);
    if store().await.is_ok() {
        return Ok(());
    }
    store().await.map(|_| ()).map_err(database_error)
}

async fn read_wallet(
    esi: &ESIClient,
    conn: &connection::Connection,
    seat_token: &str,
    rule: srp::Rule,
) -> Result<WalletRead, String> {
    let token = esi
        .passthrough_token(seat_token, conn.character_id, srp::WALLET_SCOPES)
        .await
        .map_err(describe_token_error)?;

    let now = chrono::Utc::now().timestamp();

    let journal_path = format!(
        "/corporations/{}/wallets/{}/journal",
        conn.corporation_id, rule.division
    );
    let journal = pages_until(
        |page| get_page(esi, &journal_path, &token, "wallet journal", page),
        |entries| srp::journal_page_reaches_past_window(entries, now, &rule),
    )
    .await?;

    // ESI can't filter contracts by date and doesn't document their order, so a page of old ones
    // doesn't mean the rest are old too: read them all (it keeps about 30 days)
    let contracts_path = format!("/corporations/{}/contracts", conn.corporation_id);
    let contracts =
        all_pages(|page| get_page(esi, &contracts_path, &token, "contract list", page)).await?;
    // ESI's rate limit allows about 100 pages a check
    info!(
        "SRP check of corp {} read {} contract pages",
        conn.corporation_id, contracts.pages
    );

    let data_as_of = srp::older(journal.last_modified, contracts.last_modified);
    if data_as_of.is_none() {
        warn!(
            "ESI sent no usable Last-Modified for the wallet journal or contract list; the fleet \
            page will show unpaid members as Checking"
        );
    }

    Ok(WalletRead {
        paid: srp::merge(
            srp::paid_from_journal(&journal.body, now, &rule),
            srp::paid_from_contracts(&contracts.body, conn.corporation_id, now, &rule),
        ),
        data_as_of,
    })
}

fn describe_token_error(error: ESIError) -> String {
    match error {
        ESIError::MissingScope => "SeAT didn't grant the wallet and contracts permissions for the \
            wallet character. Check the character has them in SeAT, then reconnect."
            .to_string(),
        ESIError::Status(400) | ESIError::Status(401) => {
            "SeAT refused the stored login; it may have been revoked. Reconnect.".to_string()
        }
        e => format!(
            "Couldn't get a token from SeAT ({}). Usually temporary; if it keeps happening, \
            reconnect.",
            e
        ),
    }
}

fn describe_esi_error(what: &str, error: ESIError) -> String {
    match error {
        ESIError::Status(403) => format!(
            "ESI refused to show the {}: the wallet character must be in the SRP corp, and the \
            journal needs its Junior Accountant (or Accountant) role. Ask a director to restore \
            it, then click Reconnect.",
            what
        ),
        e => format!(
            "Couldn't read the {} from ESI ({}). ESI may be down; the next check runs in a few \
            minutes.",
            what, e
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Page `page` of `pages`, holding just its own number and produced at 1000 minus it
    async fn numbered(page: i32, pages: i32) -> Result<Page<Vec<i32>>, String> {
        assert!(page <= pages, "read page {} of {}", page, pages);
        Ok(Page {
            body: vec![page],
            pages,
            last_modified: Some(1000 - i64::from(page)),
        })
    }

    #[rocket::async_test]
    async fn reads_every_page_of_a_long_list() {
        let list = all_pages(|page| numbered(page, 63)).await.unwrap();
        assert_eq!(list.body, (1..=63).collect::<Vec<_>>());
        assert_eq!(list.last_modified, Some(1000 - 63));
        assert_eq!(all_pages(|p| numbered(p, 1)).await.unwrap().body, [1]);
    }

    #[rocket::async_test]
    async fn one_failed_page_fails_the_list() {
        let list = all_pages(|page| async move {
            match page {
                12 => Err("page 12".to_string()),
                _ => numbered(page, 20).await,
            }
        });
        assert_eq!(list.await.err(), Some("page 12".to_string()));
    }

    #[rocket::async_test]
    async fn stops_at_the_page_that_is_enough() {
        let list = pages_until(|p| numbered(p, 20), |body| body.contains(&12)).await;
        assert_eq!(list.unwrap().body, (1..=12).collect::<Vec<_>>());
        let all = pages_until(|p| numbered(p, 3), |_| false).await.unwrap();
        assert_eq!((all.body, all.last_modified), (vec![1, 2, 3], Some(999)));
    }

    #[test]
    fn errors_say_what_to_do() {
        assert!(describe_token_error(ESIError::MissingScope).contains("SeAT"));
        assert!(describe_token_error(ESIError::Status(401)).ends_with("Reconnect."));
        let refused = describe_esi_error("wallet journal", ESIError::Status(403));
        assert!(refused.contains("wallet journal") && refused.contains("Junior Accountant"));
        assert!(describe_esi_error("contract list", ESIError::Status(503)).contains("next check"));
    }
}
