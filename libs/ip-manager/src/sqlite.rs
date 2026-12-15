use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr},
    ops::RangeInclusive,
    str::FromStr,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use sqlx::{
    ConnectOptions, Sqlite,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
    },
};
use tracing::debug;

use crate::{ClientInfo, IpState, State, Storage};

/// Storage backed by SQLite via two connection pools.
///
/// SQLite permits only a single writer at a time. To stop that single-writer
/// model from producing `SQLITE_BUSY` under load, every write goes through a
/// dedicated [`write`](Self::write) pool capped at **one** connection: writers
/// are serialized in-process, so a deferred transaction can never race another
/// writer while upgrading its read lock into a write lock (the source of the
/// transient errors the `reserve_first` retry loop guards against). Reads use a
/// separate multi-connection [`read`](Self::read) pool; in WAL mode they run
/// concurrently with the single writer.
///
/// Serializing on one writer connection gives us the guarantee `BEGIN IMMEDIATE`
/// would -- the write lock is effectively held for the whole transaction with no
/// competing writer -- without the manual `BEGIN IMMEDIATE` that sqlx 0.9 cannot
/// issue drop-safely (a cancelled future would return a connection to the pool
/// mid-transaction and wedge the single writer).
///
/// In-memory databases cannot use this split: each connection to `:memory:` is a
/// *separate* database, so `read` and `write` are clones of one single-connection
/// pool (see [`SqliteDb::new`]).
#[derive(Debug, Clone)]
pub struct SqliteDb {
    read: SqlitePool,
    write: SqlitePool,
}

impl SqliteDb {
    pub async fn new(uri: impl AsRef<str>) -> Result<Self, sqlx::Error> {
        let uri = uri.as_ref();
        // Each connection to an in-memory database gets its own private database,
        // so reads and writes must share a single connection. WAL is also a no-op
        // for in-memory databases.
        let is_memory = uri.contains(":memory:") || uri.contains("mode=memory");

        let base = SqliteConnectOptions::from_str(uri)?
            // NORMAL is durable under WAL and much faster than FULL.
            .synchronous(SqliteSynchronous::Normal)
            .create_if_missing(true)
            // make sqlite log queries at trace level so we don't get a bloated log on `info`
            .log_statements(tracing::log::LevelFilter::Trace);

        if is_memory {
            // One shared connection => one in-memory database, all access serialized.
            // `min_connections(1)` keeps that connection (and the database) alive for
            // the lifetime of the pool.
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .min_connections(1)
                .connect_with(base)
                .await?;
            sqlx::migrate!("../../migrations").run(&pool).await?;
            return Ok(Self {
                read: pool.clone(),
                write: pool,
            });
        }

        // File-backed. sqlx 0.9 sets no journal mode by default, so WAL is opt-in
        // here; it lets the read pool run concurrently with the single writer.
        // `busy_timeout` also defaults to 5s but is set explicitly to document intent.
        let write_opts = base
            .clone()
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        // The single writer connection that serializes all writes (see type docs).
        let write = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(write_opts)
            .await?;
        // Migrate on the writer; this also creates the file and switches it to WAL
        // before any reader opens it.
        sqlx::migrate!("../../migrations").run(&write).await?;

        // Readers inherit WAL from the on-disk file the writer just created, so the
        // read pool needs no journal-mode pragma of its own (which would attempt a
        // write). Default pool size gives several concurrent readers.
        let read = SqlitePoolOptions::new().connect_with(base).await?;

        Ok(Self { read, write })
    }
}

#[async_trait]
impl Storage for SqliteDb {
    // TODO: consider alternate error type
    type Error = sqlx::Error;

    /// find the next expired IP in the range, or where client_id matches,
    /// and update it with the new client_id & expiry & state
    /// NOTE: always sets probation = false
    async fn next_expired(
        &self,
        range: RangeInclusive<IpAddr>,
        network: IpAddr,
        id: &[u8],
        expires_at: SystemTime,
        state: Option<IpState>,
    ) -> Result<Option<IpAddr>, Self::Error> {
        match (*range.start(), *range.end(), network) {
            (IpAddr::V4(start), IpAddr::V4(end), IpAddr::V4(_network)) => {
                let start_ip = u32::from(start) as i64;
                let end_ip = u32::from(end) as i64;
                let now = util::systime_epoch(SystemTime::now());
                let (leased, _probate) = state.unwrap_or(IpState::Reserve).into();

                Ok(util::update_next_expired(
                    &self.write,
                    now,
                    id,
                    start_ip,
                    end_ip,
                    util::systime_epoch(expires_at),
                    leased,
                )
                .await?)
            }
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    /// find next available IP in the range and insert an entry for this id
    async fn insert_max_in_range(
        &self,
        range: RangeInclusive<IpAddr>,
        // TODO should not mix Ip and Ipv4 in args
        exclusions: &HashSet<Ipv4Addr>,
        network: IpAddr,
        id: &[u8],
        expires_at: SystemTime,
        state: Option<IpState>,
    ) -> Result<Option<IpAddr>, Self::Error> {
        // a different Error type here would let us remove Option
        // Option is currently doing work as the method to say "can't find an IP in the range",
        // this should probably be an error variant
        match (*range.start(), *range.end(), network) {
            (IpAddr::V4(start), IpAddr::V4(end), IpAddr::V4(network)) => {
                let start_ip = u32::from(start) as i64;
                let end_ip = u32::from(end) as i64;
                // allocation needed for future
                let id = id.to_vec();

                debug!("no expired entries, finding start of range");
                // TRANSACTION START
                let mut conn = self.write.begin().await?;
                // we only use this IP to find what the next available should be
                let ip = match util::max_in_range(&mut *conn, start_ip, end_ip).await? {
                    Some(State::Leased(cur) | State::Reserved(cur) | State::Probated(cur)) => {
                        let start = cur.ip;
                        let end = *range.end();
                        debug!(?start, "get next IP starting from");
                        util::inc_ip(start, end, exclusions)
                    }
                    None => {
                        debug!(start = ?range.start(), "using start of range");
                        // no IPs in range, so it must be empty. Use the first
                        // address that isn't excluded.
                        ipnet::Ipv4AddrRange::new(start, end)
                            .find(|ip| !exclusions.contains(ip))
                            .map(IpAddr::V4)
                    }
                };
                if let Some(IpAddr::V4(v4_ip)) = ip {
                    util::insert(
                        &mut *conn,
                        u32::from(v4_ip) as i64,
                        u32::from(network) as i64,
                        &id,
                        util::systime_epoch(expires_at),
                        state.map(|s| s.into()),
                    )
                    .await?;
                    // TRANSACTION COMMIT
                    conn.commit().await?;
                    Ok(ip)
                } else {
                    debug!("unable to find start of range");
                    // TRANSACTION ROLLBACK
                    conn.rollback().await?;
                    Ok(None)
                }
            }
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn update_expired(
        &self,
        ip: IpAddr,
        state: Option<IpState>,
        id: &[u8],
        expires_at: SystemTime,
    ) -> Result<bool, Self::Error> {
        let (lease, probation) = state.unwrap_or(IpState::Reserve).into();
        match ip {
            IpAddr::V4(ip) => Ok(util::update_expired(
                &self.write,
                u32::from(ip) as i64,
                id,
                util::systime_epoch(expires_at),
                util::systime_epoch(SystemTime::now()),
                lease,
                probation,
            )
            .await?
            .is_some()),
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn update_unexpired(
        &self,
        ip: IpAddr,
        state: IpState,
        id: &[u8],
        expires_at: SystemTime,
        new_id: Option<&[u8]>,
    ) -> Result<Option<IpAddr>, Self::Error> {
        let (lease, probation) = state.into();
        match ip {
            IpAddr::V4(ip) => {
                util::update_unexpired(
                    &self.write,
                    u32::from(ip) as i64,
                    id,
                    util::systime_epoch(expires_at),
                    util::systime_epoch(SystemTime::now()),
                    lease,
                    probation,
                    new_id,
                )
                .await
            }
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn update_ip(
        &self,
        ip: IpAddr,
        state: IpState,
        id: Option<&[u8]>,
        expires_at: SystemTime,
    ) -> Result<Option<State>, Self::Error> {
        let (lease, probation) = state.into();
        match ip {
            IpAddr::V4(ip) => {
                util::update_ip(
                    &self.write,
                    u32::from(ip) as i64,
                    id,
                    util::systime_epoch(expires_at),
                    lease,
                    probation,
                )
                .await
            }
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn insert(
        &self,
        ip: IpAddr,
        network: IpAddr,
        id: &[u8],
        expires_at: SystemTime,
        state: Option<IpState>,
    ) -> Result<(), Self::Error> {
        match (ip, network) {
            (IpAddr::V4(ip), IpAddr::V4(network)) => {
                let ip = u32::from(ip) as i64;
                let network = u32::from(network) as i64;
                let expires_at = util::systime_epoch(expires_at);
                let state = state.map(|s| s.into());
                util::insert(&self.write, ip, network, id, expires_at, state).await
            }
            _ => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn get(&self, ip: IpAddr) -> Result<Option<State>, Self::Error> {
        match ip {
            IpAddr::V4(ip) => {
                let ip = u32::from(ip) as i64;
                util::find(&self.read, ip).await
            }
            IpAddr::V6(_ip) => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn get_id(&self, id: &[u8]) -> Result<Option<IpAddr>, Self::Error> {
        util::find_by_id(&self.read, id, util::systime_epoch(SystemTime::now())).await
    }

    async fn release_ip(&self, ip: IpAddr, id: &[u8]) -> Result<Option<ClientInfo>, Self::Error> {
        match ip {
            IpAddr::V4(ip) => {
                let ip = u32::from(ip) as i64;
                util::release_ip(&self.write, ip, id).await
            }
            IpAddr::V6(_ip) => {
                panic!("ipv6 not yet implemented");
            }
        }
    }

    async fn delete(&self, ip: IpAddr) -> Result<(), Self::Error> {
        match ip {
            IpAddr::V4(ip) => {
                let ip = u32::from(ip) as i64;
                let mut conn = self.write.begin().await?;
                util::delete(&mut *conn, ip).await?;
                conn.commit().await?;
                Ok(())
            }
            IpAddr::V6(_ip) => {
                panic!("ipv6 not yet implemented");
            }
        }
    }
    async fn count(&self, state: IpState) -> Result<usize, Self::Error> {
        let (lease, probation) = state.into();
        util::count(
            &self.read,
            lease,
            probation,
            util::systime_epoch(SystemTime::now()),
        )
        .await
    }

    async fn select_all(&self) -> Result<Vec<State>, Self::Error> {
        util::select_all(&self.read).await
    }
}

mod util {
    use std::net::Ipv4Addr;

    use crate::State;

    use super::*;
    pub fn systime_epoch(time: SystemTime) -> i64 {
        // / get secs as i64 (for use in sqlite) from epoch to `time`
        time.duration_since(SystemTime::UNIX_EPOCH)
            .expect("failed to get system time")
            .as_secs() as i64
    }

    pub fn to_systime(time: i64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(time as u64)
    }

    pub async fn delete<'a, E>(conn: E, ip: i64) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        sqlx::query!("DELETE FROM leases WHERE ip = ?1", ip)
            .execute(conn)
            .await?;
        Ok(())
    }

    pub async fn release_ip(
        conn: &SqlitePool,
        ip: i64,
        id: &[u8],
    ) -> Result<Option<ClientInfo>, sqlx::Error> {
        let mut trans = conn.begin().await?;
        // A probated address stays out of the pool for its whole probation
        // period, so it can't be released (e.g. by a DECLINE then RELEASE).
        let cur = sqlx::query!(
            "SELECT * FROM leases WHERE ip = ?1 AND client_id = ?2 AND probation = FALSE",
            ip,
            id
        )
        .fetch_optional(&mut *trans)
        .await?
        .map(|cur| ClientInfo {
            ip: IpAddr::V4(Ipv4Addr::from(cur.ip as u32)),
            id: cur.client_id.map(|v| v.to_vec()),
            network: IpAddr::V4(Ipv4Addr::from(cur.network as u32)),
            expires_at: to_systime(cur.expires_at),
        });
        // Only release if (ip, id) matched, so a client can't release an
        // address held by someone else. Expire and unassign the row instead of
        // deleting it: new addresses are allocated above the highest row in
        // the range, so a deleted row below it would never be reused. An
        // expired row is reclaimed by `next_expired`.
        if cur.is_some() {
            util::update_ip(&mut *trans, ip, None, 0, false, false).await?;
        }
        trans.commit().await?;
        Ok(cur)
    }

    /// Inserts ip/network/client_id/expires_at into db.
    /// If state is Some, we will insert the leased/probation state too.
    /// if None then we use the default column type
    pub async fn insert<'a, E>(
        conn: E,
        ip: i64,
        network: i64,
        client_id: &[u8],
        expires_at: i64,
        state: Option<(bool, bool)>,
    ) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        match state {
            Some((leased, probation)) => {
                sqlx::query!(
                    r#"INSERT INTO leases
                    (ip, client_id, expires_at, network, leased, probation)
                VALUES
                    (?1, ?2, ?3, ?4, ?5, ?6)"#,
                    ip,
                    client_id,
                    expires_at,
                    network,
                    leased,
                    probation
                )
                .execute(conn)
                .await?;
            }
            None => {
                sqlx::query!(
                "INSERT INTO leases (ip, client_id, expires_at, network) VALUES (?1, ?2, ?3, ?4)",
                ip,
                client_id,
                expires_at,
                network,
            )
                .execute(conn)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn find(pool: &SqlitePool, ip: i64) -> Result<Option<State>, sqlx::Error> {
        Ok(sqlx::query!("SELECT * FROM leases WHERE ip = ?1", ip)
            .fetch_optional(pool)
            .await?
            .map(|cur| {
                let info = ClientInfo {
                    ip: IpAddr::V4(Ipv4Addr::from(cur.ip as u32)),
                    id: cur.client_id.map(|v| v.to_vec()),
                    network: IpAddr::V4(Ipv4Addr::from(cur.network as u32)),
                    expires_at: to_systime(cur.expires_at),
                };
                into_clientinfo(info, cur.leased, cur.probation)
            }))
    }

    /// select all values in leases table and return them
    pub async fn select_all(pool: &SqlitePool) -> Result<Vec<State>, sqlx::Error> {
        Ok(sqlx::query!("SELECT * FROM leases")
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|cur| {
                let info = ClientInfo {
                    ip: IpAddr::V4(Ipv4Addr::from(cur.ip as u32)),
                    id: cur.client_id.map(|v| v.to_vec()),
                    network: IpAddr::V4(Ipv4Addr::from(cur.network as u32)),
                    expires_at: to_systime(cur.expires_at),
                };
                into_clientinfo(info, cur.leased, cur.probation)
            })
            .collect())
    }

    /// return a count of all rows where leased & probation & un-expired
    pub async fn count(
        pool: &SqlitePool,
        leased: bool,
        probation: bool,
        expires_at: i64,
    ) -> Result<usize, sqlx::Error> {
        Ok(sqlx::query_scalar!(
            "SELECT COUNT(ip) as count_ip FROM leases WHERE leased = ?1 AND probation = ?2 AND expires_at > ?3",
            leased,
            probation,
            expires_at
        )
        .fetch_one(pool)
        .await? as usize)
    }

    /// return the info for this client_id and if it's un-expired
    pub async fn find_by_id(
        pool: &SqlitePool,
        id: &[u8],
        now: i64,
    ) -> Result<Option<IpAddr>, sqlx::Error> {
        Ok(sqlx::query!(
            "SELECT ip
            FROM
                leases
            WHERE
                client_id = ?1 AND expires_at > ?2
            LIMIT 1",
            id,
            now
        )
        .fetch_optional(pool)
        .await?
        .map(|cur| IpAddr::V4(Ipv4Addr::from(cur.ip as u32))))
    }

    /// returns the first expired IP in a range, or where the id matches
    /// expires_at can refer to IPs under probation
    pub async fn update_next_expired<'a, E>(
        conn: E,
        // select
        now: i64,
        id: &[u8],
        start_ip: i64,
        end_ip: i64,
        // update
        expires_at: i64,
        leased: bool,
    ) -> Result<Option<IpAddr>, sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        // leased = false -> we got a discover but not yet ACK'd
        // leased = true -> we have ACK'd
        //
        // The client_id match is bounded to the range like the expired match.
        // Otherwise a client's binding in another range would be updated and
        // returned here, and the caller (seeing it out of range) would release
        // it, destroying the client's other lease.
        Ok(sqlx::query!(
            r#"
            UPDATE leases
            SET
                client_id = ?4, leased = ?5, expires_at = ?6, probation = FALSE
            WHERE ip in
               (
                   SELECT ip
                    FROM leases
                    WHERE
                        (ip >= ?2 AND ip <= ?3) AND ((expires_at < ?1) OR (client_id = ?4))
                    -- prefer the client's own address (RFC 2131 4.3.1)
                    ORDER BY (client_id IS ?4) DESC, ip LIMIT 1
                )
            RETURNING ip
            "#,
            now,
            start_ip,
            end_ip,
            id,
            leased,
            expires_at,
        )
        .fetch_optional(conn)
        .await?
        .map(|cur| IpAddr::V4(Ipv4Addr::from(cur.ip as u32))))
    }

    /// updates an entry if the ip & id match and not expired
    pub async fn update_unexpired<'a, E>(
        conn: E,
        ip: i64,
        client_id: &[u8],
        expires_at: i64,
        now: i64,
        leased: bool,
        probation: bool,
        new_id: Option<&[u8]>,
    ) -> Result<Option<IpAddr>, sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        Ok(sqlx::query!(
            r#"
            UPDATE leases
            SET
                leased = ?4, expires_at = ?5, probation = ?6, client_id = ?7
            WHERE ip in
               (
                    SELECT ip
                    FROM leases
                    WHERE
                        ((expires_at > ?1) AND (client_id = ?2) AND (ip = ?3))
                    ORDER BY ip LIMIT 1
                )
            RETURNING ip
            "#,
            now,
            client_id,
            ip,
            leased,
            expires_at,
            probation,
            new_id
        )
        .fetch_optional(conn)
        .await?
        .map(|cur| IpAddr::V4(Ipv4Addr::from(cur.ip as u32))))
    }

    /// updates an entry if the ip & id match
    /// or if the entry is expired and the ip matches
    pub async fn update_expired<'a, E>(
        conn: E,
        ip: i64,
        client_id: &[u8],
        expires_at: i64,
        now: i64,
        leased: bool,
        probation: bool,
    ) -> Result<Option<IpAddr>, sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        Ok(sqlx::query!(
            r#"
            UPDATE leases
            SET
                client_id = ?2, leased = ?4, expires_at = ?5, probation = ?6
            WHERE ip in
               (
                    SELECT ip
                    FROM leases
                    WHERE
                        ((client_id = ?2 AND ip = ?3)
                            OR (expires_at < ?1 AND ip = ?3))
                    ORDER BY ip LIMIT 1
                )
            RETURNING ip
            "#,
            now,
            client_id,
            ip,
            leased,
            expires_at,
            probation
        )
        .fetch_optional(conn)
        .await?
        .map(|cur| IpAddr::V4(Ipv4Addr::from(cur.ip as u32))))
    }

    /// get the max IP in a given range
    pub async fn max_in_range<'a, E>(
        conn: E,
        start_ip: i64,
        end_ip: i64,
    ) -> Result<Option<State>, sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        Ok(sqlx::query!(
            r#"
            SELECT
                *
            FROM
                leases
            WHERE
                ip >= ?1 AND ip <= ?2
            ORDER BY
                ip DESC
            LIMIT 1
            "#,
            start_ip,
            end_ip
        )
        .fetch_optional(conn)
        .await?
        .map(|cur| {
            let info = ClientInfo {
                ip: IpAddr::V4(Ipv4Addr::from(cur.ip as u32)),
                id: cur.client_id.map(|v| v.to_vec()),
                network: IpAddr::V4(Ipv4Addr::from(cur.network as u32)),
                expires_at: to_systime(cur.expires_at),
            };
            into_clientinfo(info, cur.leased, cur.probation)
        }))
    }

    /// The next address after `max` (the highest allocated address), up to and
    /// including `end`, skipping exclusions.
    ///
    /// `max` is skipped before filtering exclusions: filtering first lost an
    /// address whenever `max` was itself excluded (e.g. an exclusion added
    /// after it was allocated).
    pub fn inc_ip(max: IpAddr, end: IpAddr, exclusions: &HashSet<Ipv4Addr>) -> Option<IpAddr> {
        match (max, end) {
            (IpAddr::V4(ip), IpAddr::V4(end)) => ipnet::Ipv4AddrRange::new(ip, end)
                .skip(1)
                .find(|ip| !exclusions.contains(ip))
                .map(IpAddr::V4),
            (IpAddr::V6(ip), IpAddr::V6(end)) => {
                // TODO: handle exclusions v6
                ipnet::IpAddrRange::from(ipnet::Ipv6AddrRange::new(ip, end)).nth(1)
            }
            _ => None,
        }
    }
    fn into_clientinfo(info: ClientInfo, leased: bool, probation: bool) -> State {
        if leased {
            State::Leased(info)
        } else if probation {
            State::Probated(info)
        } else {
            State::Reserved(info)
        }
    }

    pub async fn update_ip<'a, E>(
        conn: E,
        ip: i64,
        client_id: Option<&[u8]>,
        expires_at: i64,
        leased: bool,
        probation: bool,
    ) -> Result<Option<State>, sqlx::Error>
    where
        E: sqlx::Executor<'a, Database = Sqlite>,
    {
        Ok(sqlx::query!(
            r#"
            UPDATE leases
            SET
                client_id = ?2, expires_at = ?3, leased = ?4, probation = ?5
            WHERE
                ip = ?1
            RETURNING *
            "#,
            ip,
            client_id,
            expires_at,
            leased,
            probation
        )
        .fetch_optional(conn)
        .await?
        .map(|cur| {
            let info = ClientInfo {
                ip: IpAddr::V4(Ipv4Addr::from(cur.ip as u32)),
                id: cur.client_id.map(|v| v.to_vec()),
                network: IpAddr::V4(Ipv4Addr::from(cur.network as u32)),
                expires_at: to_systime(cur.expires_at),
            };
            into_clientinfo(info, cur.leased, cur.probation)
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn v4(s: &str) -> IpAddr {
            s.parse().unwrap()
        }

        #[test]
        fn test_inc_ip() {
            let end = v4("10.0.0.110");
            let mut excl = HashSet::new();
            assert_eq!(inc_ip(v4("10.0.0.105"), end, &excl), Some(v4("10.0.0.106")));
            assert_eq!(inc_ip(end, end, &excl), None);
            excl.insert("10.0.0.105".parse().unwrap());
            excl.insert("10.0.0.107".parse().unwrap());
            // max is excluded: the next address is still .106, not .107
            assert_eq!(inc_ip(v4("10.0.0.105"), end, &excl), Some(v4("10.0.0.106")));
            // excluded addresses above max are skipped
            assert_eq!(inc_ip(v4("10.0.0.106"), end, &excl), Some(v4("10.0.0.108")));
            excl.insert("10.0.0.110".parse().unwrap());
            assert_eq!(inc_ip(v4("10.0.0.109"), end, &excl), None);
        }
    }
}
