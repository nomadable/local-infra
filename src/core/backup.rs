//! Backup and restore (PRD §8.6).
//!
//! A dump always lands in a **local** file, including for SSH targets: the
//! `pg_dump` stdout produced inside the remote container is streamed straight
//! down the existing SSH channel into the file (BAK-003, decision §19.6). No
//! temporary copy is ever written on the remote host.

use crate::core::activity::Activity;
use crate::core::ctx::Ctx;
use crate::core::docker;
use crate::core::error::{Error, Result};
use crate::core::exec::{Executor, SecretEnv};
use crate::core::model::{BackupFormat, BackupRecord, BackupStatus, DatabaseView, ResourceKind};
use crate::core::pg;
use crate::core::plan::{Plan, StepKind};
use crate::core::progress::{Cancel, Reporter};
use crate::core::store::Store;
use crate::core::util;
use chrono::{DateTime, Utc};
use fs4::fs_std::FileExt;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, ReadBuf};

/// Magic prefix of a `pg_dump -Fc` archive.
const CUSTOM_MAGIC: &[u8; 5] = b"PGDMP";

const CHUNK: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Naming and format detection
// ---------------------------------------------------------------------------

/// `letsbid_dev-20260831-030000.dump`. The stamp is UTC so it matches
/// [`BackupRecord::created_at`] and never repeats across a DST change.
fn backup_file_name(database: &str, at: DateTime<Utc>, f: BackupFormat) -> String {
    format!(
        "{database}-{}.{}",
        at.format("%Y%m%d-%H%M%S"),
        f.extension()
    )
}

/// Reserve the file atomically. A colliding job may choose a different name,
/// but can never remove the file that won the race.
fn reserve_backup(dir: &Path, file_name: &str) -> Result<ReservedBackup> {
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (file_name, None),
    };
    for n in 1..1000 {
        let name = if n == 1 {
            file_name.to_string()
        } else {
            match ext {
                Some(e) => format!("{stem}-{n}.{e}"),
                None => format!("{stem}-{n}"),
            }
        };
        let path = dir.join(name);
        match create_private(&path) {
            Ok(file) => {
                let backup = ReservedBackup {
                    path,
                    file,
                    keep: false,
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    backup
                        .file
                        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
                }
                FileExt::try_lock_exclusive(&backup.file)?;
                return Ok(backup);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::failed(
        "백업 파일 이름을 정할 수 없습니다",
        format!("`{}`에 같은 이름의 파일이 너무 많습니다.", dir.display()),
        "다른 저장 폴더를 지정하거나 오래된 백업을 정리하세요.",
    ))
}

struct ReservedBackup {
    path: PathBuf,
    file: std::fs::File,
    keep: bool,
}

impl ReservedBackup {
    fn still_owns_path(&self) -> bool {
        match (self.file.metadata(), std::fs::symlink_metadata(&self.path)) {
            (Ok(open), Ok(path)) => same_file(&open, &path),
            _ => false,
        }
    }
}

impl Drop for ReservedBackup {
    fn drop(&mut self) {
        if !self.keep && self.still_owns_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

// Do not unlink a path when its identity cannot be established.
#[cfg(not(unix))]
fn same_file(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    false
}

/// The archive header wins over the file name, because a renamed dump is far
/// more common than a mislabelled one. Without a header the extension decides,
/// and anything unrecognised is treated as plain SQL — a file that is not a
/// custom archive cannot be one.
pub fn detect_format(file: &Path) -> BackupFormat {
    use std::io::Read;
    if let Ok(mut handle) = std::fs::File::open(file) {
        let mut magic = [0u8; CUSTOM_MAGIC.len()];
        if handle.read_exact(&mut magic).is_ok() && &magic == CUSTOM_MAGIC {
            return BackupFormat::Custom;
        }
    }
    format_from_extension(file)
}

fn format_from_extension(file: &Path) -> BackupFormat {
    match file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("dump") | Some("custom") | Some("pgdump") | Some("backup") | Some("bak") => {
            BackupFormat::Custom
        }
        _ => BackupFormat::Plain,
    }
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

fn run_plan(v: &DatabaseView, path: &Path, f: BackupFormat, previous: usize) -> Plan {
    let mut plan = Plan::new(format!("`{}` 백업", v.database.database_name))
        .step_detailed(
            StepKind::Verify,
            format!("엔진 {} 상태 확인", v.engine.container_name),
            format!("Target {}", v.target.display_name),
        )
        .step_detailed(
            StepKind::New,
            format!("pg_dump 실행 ({} 형식)", f.as_str()),
            format!(
                "컨테이너 안에서 {} 계정으로 실행합니다.",
                v.engine.admin_user
            ),
        )
        .step_detailed(
            StepKind::New,
            "로컬 파일로 저장",
            format!("{} (0600)", path.display()),
        )
        .step(StepKind::Verify, "SHA-256 체크섬 계산");
    if v.target.is_remote() {
        plan = plan.warn(
            "원격 백업은 SSH 스트림으로 곧바로 로컬 파일에 저장됩니다. VPS에는 아무것도 남지 않습니다.",
        );
    }
    if let Some(size) = v.stats.size_bytes {
        plan = plan.warn(format!(
            "대상 DB 크기는 약 {}입니다. 저장 폴더의 여유 공간을 확인하세요.",
            util::human_bytes(size.max(0) as u64)
        ));
    }
    if previous > 0 {
        plan = plan.warn(format!(
            "이 DB의 기존 백업 기록 {previous}건은 그대로 유지됩니다."
        ));
    }
    plan
}

pub async fn plan_run(
    ctx: &Ctx,
    v: &DatabaseView,
    out_dir: &Path,
    f: BackupFormat,
) -> Result<Plan> {
    let previous = ctx.store.list_backups(Some(&v.database.id))?.len();
    let path = out_dir.join(backup_file_name(&v.database.database_name, util::now(), f));
    Ok(run_plan(v, &path, f, previous))
}

/// BAK-001/002/003/004/007. Streams the dump into a local `0600` file,
/// reports transferred bytes, and can be cancelled at any chunk boundary. A
/// cancelled or failed run deletes the partial file and leaves a `failed`
/// record behind so the attempt is still visible.
pub async fn run(
    ctx: &Ctx,
    v: &DatabaseView,
    out_dir: &Path,
    f: BackupFormat,
    r: &Reporter,
    c: &Cancel,
) -> Result<BackupRecord> {
    ctx.require_write_lock()?;
    let x = ctx.executor(&v.target)?;
    std::fs::create_dir_all(out_dir)?;
    let directory = std::fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());

    let created_at = util::now();
    let mut reserved = reserve_backup(
        &directory,
        &backup_file_name(&v.database.database_name, created_at, f),
    )?;
    let path = reserved.path.clone();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup")
        .to_string();

    let mut record = BackupRecord {
        id: util::new_id(),
        resource_id: v.database.id.clone(),
        resource_kind: ResourceKind::Database,
        storage_location: directory.display().to_string(),
        file_name,
        format: f,
        size: 0,
        checksum: String::new(),
        status: BackupStatus::Running,
        created_at,
    };
    ctx.store.insert_backup(&record)?;

    let mut act = Activity::start(
        &ctx.store,
        ctx.origin,
        "backup",
        "run",
        format!(
            "`{}`을(를) {} 형식으로 백업",
            v.database.database_name,
            f.as_str()
        ),
    )?
    .on_target(&v.target.id)
    .on_resource(&v.database.id);

    let mut result = run_inner(&x, v, f, &reserved, &mut record, r, c, &mut act).await;
    if result.is_ok() && !reserved.still_owns_path() {
        result = Err(Error::failed(
            "백업 파일 경로가 변경되었습니다",
            format!(
                "`{}`이(가) 생성한 파일을 가리키지 않습니다.",
                path.display()
            ),
            "저장 폴더를 확인한 뒤 다시 백업하세요.",
        ));
    }
    match &result {
        Ok(()) => {
            if let Err(e) = finish_backup(&ctx.store, v, &mut reserved, &mut record, r) {
                result = Err(e);
            } else {
                act.step(format!("{} 저장", path.display()));
                r.step_done(3);
            }
        }
        Err(_) => {
            record.status = BackupStatus::Failed;
            record.size = 0;
            record.checksum.clear();
            let _ = ctx.store.insert_backup(&record);
        }
    }
    act.finish(&result);
    result.map(|()| record)
}

fn finish_backup(
    store: &Store,
    v: &DatabaseView,
    reserved: &mut ReservedBackup,
    record: &mut BackupRecord,
    reporter: &Reporter,
) -> Result<()> {
    // The synchronized dump is valuable even if either metadata update fails.
    reserved.keep = true;
    record.status = BackupStatus::Ok;
    store.insert_backup(record).map_err(|e| {
        Error::failed(
            "백업 기록을 저장하지 못했습니다",
            format!(
                "완성된 백업은 `{}`에 보존되었습니다: {e}",
                reserved.path.display()
            ),
            "파일을 안전한 곳에 보관하고 상태 저장소를 확인하세요.",
        )
    })?;
    if let Err(e) = store.update_database_backup_time(&v.database.id, &util::now()) {
        reporter.log(format!(
            "백업 파일은 보존했지만 원본 DB의 백업 시각을 갱신하지 못했습니다: {e}"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    x: &Executor,
    v: &DatabaseView,
    f: BackupFormat,
    reserved: &ReservedBackup,
    record: &mut BackupRecord,
    r: &Reporter,
    c: &Cancel,
    act: &mut Activity<'_>,
) -> Result<()> {
    c.check()?;
    let argv = pg::dump_argv(x.docker_bin(), &v.engine, &v.database.database_name, f);

    r.step(1, 3, format!("{} 덤프 중", v.database.database_name));
    let mut sink = tokio::fs::File::from_std(reserved.file.try_clone()?);
    let (out, bytes) = x
        .stream_out(&argv, &SecretEnv::new(), &mut sink, c, r)
        .await?;
    sink.flush().await?;
    sink.sync_all().await?;
    if !out.ok() {
        return Err(x.failure(
            &argv,
            &out,
            &format!("`{}` 백업에 실패했습니다", v.database.database_name),
            "엔진이 실행 중인지, DB 이름이 정확한지 확인한 뒤 다시 시도하세요.",
        ));
    }
    if bytes == 0 {
        return Err(Error::failed(
            format!("`{}` 백업 결과가 비어 있습니다", v.database.database_name),
            "pg_dump가 한 바이트도 출력하지 않았습니다.",
            "엔진 로그를 확인한 뒤 다시 시도하세요.",
        ));
    }
    act.step(format!("{} 덤프 완료", util::human_bytes(bytes)));
    r.step_done(1);

    r.step(2, 3, "체크섬 계산");
    record.size = bytes;
    sink.seek(std::io::SeekFrom::Start(0)).await?;
    record.checksum = sha256_reader(&mut sink).await?;
    r.step_done(2);

    r.step(3, 3, "기록 갱신");
    Ok(())
}

/// A dump may contain every row of a project's data, so it is never
/// world-readable, not even for an instant (PRD §11.2).
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

/// Which client tool consumes each dump format on the way back in.
fn restore_tool(f: BackupFormat) -> &'static str {
    match f {
        BackupFormat::Custom => "pg_restore",
        BackupFormat::Plain => "psql",
        // Object archives belong to a MinIO engine and never reach this module.
        BackupFormat::Objects => "mc",
    }
}

fn restore_plan(
    file: &Path,
    size: u64,
    f: BackupFormat,
    v: &DatabaseView,
    overwrite: bool,
    exists: bool,
    has_objects: bool,
) -> Plan {
    let mut plan = Plan::new(format!("`{}`(으)로 복원", v.database.database_name)).step_detailed(
        StepKind::Verify,
        "백업 파일 확인",
        format!(
            "{} · {} · {} 형식",
            file.display(),
            util::human_bytes(size),
            f.as_str()
        ),
    );
    if has_objects {
        if overwrite {
            plan = plan.step_detailed(
                StepKind::Destroy,
                format!("`{}`의 기존 데이터를 덮어씁니다", v.database.database_name),
                "백업에 없는 객체를 포함해 DB 전체가 교체됩니다.",
            );
        } else {
            plan = plan.warn(format!(
                "대상 DB `{}`에 이미 데이터가 있어 복원이 거부됩니다. \
                 덮어쓰려면 overwrite를 지정하세요.",
                v.database.database_name
            ));
        }
    } else if exists {
        plan = plan.step_detailed(
            StepKind::Reuse,
            format!("`{}`은(는) 비어 있습니다", v.database.database_name),
            "덮어써지는 데이터가 없습니다.",
        );
    } else {
        plan = plan.step(
            StepKind::New,
            format!("`{}` DB를 복원합니다", v.database.database_name),
        );
    }
    if exists && (overwrite || !has_objects) {
        plan = plan.warn(
            "원래 DB는 접속을 차단하고 별도 이름으로 보존합니다. 추가 저장 공간이 필요합니다.",
        );
    }
    plan = plan
        .step_detailed(
            StepKind::New,
            format!("{} 실행", restore_tool(f)),
            format!(
                "임시 DB에 파일을 복원한 뒤 대상 DB와 교체합니다 (Target {}).",
                v.target.display_name
            ),
        )
        .step_detailed(
            StepKind::Verify,
            format!("소유권을 {}(으)로 재설정", v.database.username),
            "복원된 객체가 프로젝트 계정 소유가 되도록 정리합니다.",
        );
    plan.warn(
        "신뢰할 수 있는 백업만 복원하세요. 덤프는 관리자 권한으로 명령을 실행해 다른 DB도 변경할 수 있습니다.",
    )
}

/// BAK-006: the preview always says, in words, whether data will be lost.
pub async fn plan_restore(
    ctx: &Ctx,
    file: &Path,
    v: &DatabaseView,
    overwrite: bool,
) -> Result<Plan> {
    let source = prepare_restore(&ctx.store, file).await?;
    let x = ctx.executor(&v.target)?;
    let exists = pg::database_exists(&x, &v.engine, &v.database.database_name).await?;
    let has_objects =
        exists && pg::has_user_objects(&x, &v.engine, &v.database.database_name).await?;
    let plan = restore_plan(
        file,
        source.size,
        source.format,
        v,
        overwrite,
        exists,
        has_objects,
    );
    Ok(if source.recorded {
        plan
    } else {
        plan.warn(
            "이 파일의 백업 기록이 없어 원래 체크섬과 대조할 수 없습니다. 파일이 완전한지 확인하세요.",
        )
    })
}

/// BAK-005/006. Refuses to touch a database that already holds user objects
/// unless `overwrite` was granted explicitly.
pub async fn restore(
    ctx: &Ctx,
    file: &Path,
    v: &DatabaseView,
    overwrite: bool,
    r: &Reporter,
    c: &Cancel,
) -> Result<Option<String>> {
    ctx.require_write_lock()?;
    let source = prepare_restore(&ctx.store, file).await?;
    let x = ctx.executor(&v.target)?;
    docker::require_managed(&x, &v.engine.container_name).await?;

    let mut act = Activity::start(
        &ctx.store,
        ctx.origin,
        "backup",
        "restore",
        format!(
            "`{}`을(를) `{}`(으)로 복원{}",
            file.display(),
            v.database.database_name,
            if overwrite { " (덮어쓰기)" } else { "" }
        ),
    )?
    .on_target(&v.target.id)
    .on_resource(&v.database.id);
    if !source.recorded {
        let notice =
            "백업 기록이 없어 원래 체크섬과 대조할 수 없습니다. 파일의 출처와 완전성을 확인하세요.";
        r.log(notice);
        act.step(notice);
    }

    let result = restore_inner(&x, source, v, overwrite, r, c, &mut act).await;
    act.finish(&result);
    result
}

struct RestoreSource {
    file: tokio::fs::File,
    size: u64,
    checksum: String,
    format: BackupFormat,
    recorded: bool,
}

/// Validate the opened file, not just its name; hold its shared lock through
/// the entire restore so a running linf backup cannot be consumed midway.
async fn prepare_restore(store: &Store, path: &Path) -> Result<RestoreSource> {
    let file = std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound(format!(
                "백업 파일 `{}`을(를) 찾을 수 없습니다.",
                path.display()
            ))
        } else {
            e.into()
        }
    })?;
    FileExt::try_lock_shared(&file).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            Error::Refused("백업 파일이 아직 작성 중입니다. 완료된 뒤 다시 시도하세요.".into())
        } else {
            e.into()
        }
    })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(Error::Refused(
            "비어 있거나 일반 파일이 아닌 백업은 복원할 수 없습니다.".into(),
        ));
    }
    let mut file = tokio::fs::File::from_std(file);
    let mut prefix = [0u8; CUSTOM_MAGIC.len()];
    let n = (metadata.len() as usize).min(prefix.len());
    file.read_exact(&mut prefix[..n]).await?;
    let format = if n == CUSTOM_MAGIC.len() && &prefix == CUSTOM_MAGIC {
        BackupFormat::Custom
    } else {
        if format_from_extension(path) == BackupFormat::Custom {
            return Err(Error::Refused(
                "custom 백업의 파일 헤더가 올바르지 않습니다.".into(),
            ));
        }
        file.seek(std::io::SeekFrom::Start(0)).await?;
        if !has_sql_statement(&mut file).await? {
            return Err(Error::Refused(
                "실행할 SQL이 없는 백업은 복원할 수 없습니다.".into(),
            ));
        }
        BackupFormat::Plain
    };
    let canonical = std::fs::canonicalize(path)?;
    let mut checksums = Vec::new();
    for record in store.list_backups(None)? {
        let recorded_path = record.path();
        let matches_path = std::fs::canonicalize(&recorded_path)
            .map(|p| p == canonical)
            .unwrap_or(false);
        let matches_inode = std::fs::metadata(&recorded_path)
            .map(|m| same_file(&metadata, &m))
            .unwrap_or(false);
        if !matches_path && !matches_inode {
            continue;
        }
        if record.resource_kind != ResourceKind::Database
            || record.status != BackupStatus::Ok
            || record.format != format
            || record.size != metadata.len()
            || record.checksum.is_empty()
        {
            return Err(Error::Refused(
                "백업이 완료되지 않았거나 파일 크기, 형식 또는 체크섬이 기록과 다릅니다.".into(),
            ));
        }
        checksums.push(record.checksum);
    }
    file.seek(std::io::SeekFrom::Start(0)).await?;
    let checksum = sha256_reader(&mut file).await?;
    if checksums
        .iter()
        .any(|expected| !expected.eq_ignore_ascii_case(&checksum))
    {
        return Err(Error::Refused(
            "백업 파일의 체크섬이 기록과 다릅니다.".into(),
        ));
    }
    file.seek(std::io::SeekFrom::Start(0)).await?;
    Ok(RestoreSource {
        file,
        size: metadata.len(),
        checksum,
        format,
        recorded: !checksums.is_empty(),
    })
}

/// Ignore leading SQL comments and psql meta-commands. A comment-only file
/// otherwise makes psql succeed while replacing the destination with nothing.
async fn has_sql_statement(file: &mut tokio::fs::File) -> Result<bool> {
    enum State {
        Code,
        Dash,
        Slash,
        Line,
        Meta,
        Block { depth: usize, marker: u8 },
    }
    let mut state = State::Code;
    let mut chunk = [0u8; 8192];
    loop {
        let n = file.read(&mut chunk).await?;
        if n == 0 {
            return Ok(matches!(state, State::Dash | State::Slash));
        }
        for &byte in &chunk[..n] {
            state = match state {
                State::Code if byte.is_ascii_whitespace() => State::Code,
                State::Code if byte == b'-' => State::Dash,
                State::Code if byte == b'/' => State::Slash,
                State::Code if byte == b'\\' => State::Meta,
                State::Code => return Ok(true),
                State::Dash if byte == b'-' => State::Line,
                State::Slash if byte == b'*' => State::Block {
                    depth: 1,
                    marker: 0,
                },
                State::Dash | State::Slash => return Ok(true),
                State::Line | State::Meta if byte == b'\n' => State::Code,
                State::Line => State::Line,
                State::Meta => State::Meta,
                State::Block {
                    depth,
                    marker: b'/',
                } if byte == b'*' => State::Block {
                    depth: depth.saturating_add(1),
                    marker: 0,
                },
                State::Block {
                    depth: 1,
                    marker: b'*',
                } if byte == b'/' => State::Code,
                State::Block {
                    depth,
                    marker: b'*',
                } if byte == b'/' => State::Block {
                    depth: depth - 1,
                    marker: 0,
                },
                State::Block { depth, .. } => State::Block {
                    depth,
                    marker: if byte == b'*' || byte == b'/' {
                        byte
                    } else {
                        0
                    },
                },
            };
        }
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: AsyncRead + Unpin> AsyncRead for HashingReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            this.hasher.update(&buf.filled()[before..]);
        }
        result
    }
}

async fn database_oid(x: &Executor, v: &DatabaseView) -> Result<Option<u32>> {
    let sql = format!(
        "SELECT oid FROM pg_database WHERE datname = {};",
        pg::quote_literal(&v.database.database_name)
    );
    let value = pg::psql_scalar(x, &v.engine, &sql).await?;
    if value.is_empty() {
        return Ok(None);
    }
    value.parse().map(Some).map_err(|_| {
        Error::failed(
            "대상 DB를 확인하지 못했습니다",
            "DB 식별자가 올바르지 않습니다.",
            "엔진 상태를 확인하세요.",
        )
    })
}

/// Both renames commit together; a failed rename leaves the original name and
/// data in place. A transaction-scoped lock serializes other linf restores.
fn swap_sql(database: &str, staging: &str, previous: &str, oid: Option<u32>) -> String {
    let db_literal = pg::quote_literal(database);
    let guard = match oid {
        Some(oid) => format!(
            "IF NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = {db_literal} AND oid = {oid}) \
             THEN RAISE EXCEPTION 'restore target changed'; END IF;"
        ),
        None => format!(
            "IF EXISTS (SELECT 1 FROM pg_database WHERE datname = {db_literal}) \
             THEN RAISE EXCEPTION 'restore target changed'; END IF;"
        ),
    };
    let rename_original = if oid.is_some() {
        format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = {db_literal} \
             AND pid <> pg_backend_pid();\n\
             DO $linf$ BEGIN FOR attempt IN 1..100 LOOP \
             PERFORM pg_stat_clear_snapshot(); \
             EXIT WHEN NOT EXISTS (SELECT 1 FROM pg_stat_activity \
             WHERE datname = {db_literal} AND pid <> pg_backend_pid()); \
             PERFORM pg_sleep(0.1); END LOOP; END $linf$;\n\
             ALTER DATABASE {} RENAME TO {};\n\
             ALTER DATABASE {} WITH ALLOW_CONNECTIONS false;\n",
            pg::quote_ident(database),
            pg::quote_ident(previous),
            pg::quote_ident(previous)
        )
    } else {
        String::new()
    };
    format!(
        "BEGIN;\nSET LOCAL lock_timeout = '10s';\n\
         SELECT pg_advisory_xact_lock(hashtextextended({db_literal}, 0));\n\
         DO $linf$ BEGIN {guard} END $linf$;\n\
         {rename_original}ALTER DATABASE {} RENAME TO {};\nCOMMIT;",
        pg::quote_ident(staging),
        pg::quote_ident(database)
    )
}

async fn restore_inner(
    x: &Executor,
    source: RestoreSource,
    v: &DatabaseView,
    overwrite: bool,
    r: &Reporter,
    c: &Cancel,
    act: &mut Activity<'_>,
) -> Result<Option<String>> {
    c.check()?;
    let database = &v.database.database_name;
    r.step(1, 3, "대상 DB 확인");
    let oid = database_oid(x, v).await?;
    if oid.is_some() && !overwrite && pg::has_user_objects(x, &v.engine, database).await? {
        return Err(Error::Refused(format!(
            "대상 DB `{database}`에 이미 데이터가 있습니다. 덮어쓰려면 overwrite를 지정하세요."
        )));
    }
    let staging = format!("linf_restore_{}", uuid::Uuid::new_v4().simple());
    let previous = format!("linf_previous_{}", uuid::Uuid::new_v4().simple());
    let mut progress = pg::CreationProgress::default();
    let result: Result<Option<String>> = async {
        pg::create_database_owned_by(x, &v.engine, &staging, &v.database.username, &mut progress).await?;
        act.step(format!("임시 DB {staging} 생성"));
        r.step_done(1);
        c.check()?;

        r.step(2, 3, format!("{} 실행", restore_tool(source.format)));
        let argv = pg::restore_argv(x.docker_bin(), &v.engine, &staging, source.format);
        let mut reader = HashingReader { inner: source.file, hasher: Sha256::new() };
        let (out, bytes) = x.stream_in(&argv, &SecretEnv::new(), &mut reader, c, r).await?;
        if !out.ok() {
            let next = if source.format == BackupFormat::Plain {
                "SQL 백업을 확인하세요. 이전 백업에 없는 원본 소유 역할이 필요하면 해당 역할을 복구하거나 원본에서 새로 백업하세요."
            } else {
                "백업 파일 형식과 대상 DB 상태를 확인한 뒤 다시 시도하세요."
            };
            return Err(x.failure(
                &argv,
                &out,
                &format!("`{database}` 복원에 실패했습니다"),
                next,
            ));
        }
        let checksum = hex_digest(reader.hasher);
        if bytes != source.size || checksum != source.checksum {
            return Err(Error::Refused("복원 중 백업 파일이 변경되었습니다. 원래 DB는 유지됩니다.".into()));
        }
        act.step(format!("{} 복원", util::human_bytes(bytes)));
        r.step_done(2);

        r.step(3, 3, "소유권 재설정 및 DB 교체");
        pg::take_ownership(x, &v.engine, &staging, &v.database.username).await?;
        c.check()?;
        if oid.is_some() && !overwrite && pg::has_user_objects(x, &v.engine, database).await? {
            return Err(Error::Refused("복원 중 대상 DB에 데이터가 생겨 교체하지 않았습니다.".into()));
        }
        if let Err(e) = pg::psql(x, &v.engine, &swap_sql(database, &staging, &previous, oid)).await {
            return Err(Error::failed(
                "DB 교체 결과를 확인하지 못했습니다",
                format!(
                    "{e}. 기존 DB는 `{database}` 또는 `{previous}` 이름으로 보존됩니다."
                ),
                "관리자 연결에서 두 DB 이름을 확인한 뒤 다시 시도하세요.",
            ));
        }
        progress.database_created = false;
        if oid.is_some() {
            let notice = format!(
                "기존 DB `{previous}`은(는) 접속을 차단한 채 보존되었습니다. 관리자 연결에서 \
                 ALTER DATABASE {} WITH ALLOW_CONNECTIONS true; 실행 후 복구하세요.",
                pg::quote_ident(&previous)
            );
            r.log(&notice);
            act.step(&notice);
        }
        act.step(format!("소유권을 {}(으)로 이전", v.database.username));
        r.step_done(3);
        Ok(oid.map(|_| previous.clone()))
    }.await;
    if result.is_err() && progress.database_created {
        match pg::drop_created_resources(x, &v.engine, &staging, &v.database.username, &progress)
            .await
        {
            Ok(()) => act.step(format!("복원 실패로 임시 DB {staging} 정리")),
            Err(e) => {
                let notice = format!("임시 DB `{staging}` 정리에 실패했습니다: {e}");
                r.log(&notice);
                act.step(&notice);
            }
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Verification and listing
// ---------------------------------------------------------------------------

/// BAK-009: re-hash the file on disk and compare it with what was recorded
/// when the dump was written.
pub async fn verify(ctx: &Ctx, b: &BackupRecord) -> Result<bool> {
    let b = ctx
        .store
        .find_backup(&b.id)?
        .ok_or_else(|| Error::NotFound(format!("백업 `{}` 기록을 찾을 수 없습니다.", b.id)))?;
    let path = b.path();
    let file = std::fs::File::open(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound(format!(
                "백업 파일 `{}`을(를) 찾을 수 없습니다.",
                path.display()
            ))
        } else {
            e.into()
        }
    })?;
    let metadata = file.metadata()?;
    let matches = if b.status != BackupStatus::Ok
        || b.checksum.is_empty()
        || !metadata.is_file()
        || metadata.len() == 0
        || metadata.len() != b.size
    {
        false
    } else if let Err(e) = FileExt::try_lock_shared(&file) {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            false
        } else {
            return Err(e.into());
        }
    } else {
        let mut file = tokio::fs::File::from_std(file);
        sha256_reader(&mut file)
            .await?
            .eq_ignore_ascii_case(&b.checksum)
    };

    let act = Activity::start(
        &ctx.store,
        ctx.origin,
        "backup",
        "verify",
        format!(
            "`{}` 무결성 검증: {}",
            b.file_name,
            if matches { "일치" } else { "불일치" }
        ),
    )?
    .on_resource(&b.resource_id);
    act.ok();
    Ok(matches)
}

pub fn list(ctx: &Ctx, database_id: Option<&str>) -> Result<Vec<BackupRecord>> {
    ctx.store.list_backups(database_id)
}

#[cfg(test)]
async fn sha256_file(path: &Path) -> Result<String> {
    let mut handle = tokio::fs::File::open(path).await?;
    sha256_reader(&mut handle).await
}

async fn sha256_reader<R: AsyncRead + Unpin>(handle: &mut R) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = handle.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_digest(hasher))
}

fn hex_digest(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{
        AuthType, DatabaseStats, EngineInstance, EngineKind, ManagedDatabase, Target, TargetKind,
    };
    use chrono::TimeZone;

    fn target(remote: bool) -> Target {
        Target {
            id: "tgt-1".into(),
            kind: if remote {
                TargetKind::Ssh
            } else {
                TargetKind::Local
            },
            display_name: if remote {
                "dev-vps".into()
            } else {
                "local".into()
            },
            host: remote.then(|| "dev-vps".to_string()),
            ssh_port: remote.then_some(22),
            ssh_username: None,
            auth_type: remote.then_some(AuthType::Agent),
            identity_path: None,
            docker_command: "docker".into(),
            host_key_fingerprint: remote.then(|| "SHA256:abc".to_string()),
            created_at: Utc::now(),
            last_connected_at: None,
        }
    }

    fn view_of(remote: bool) -> DatabaseView {
        DatabaseView {
            database: ManagedDatabase {
                id: "db-1".into(),
                engine_instance_id: "eng-1".into(),
                project_name: "Letsbid".into(),
                database_name: "letsbid_dev".into(),
                username: "letsbid_user".into(),
                credential_ref: "database:db-1".into(),
                preferred_local_tunnel_port: None,
                created_at: Utc::now(),
                last_connection_test_at: None,
                last_backup_at: None,
            },
            engine: EngineInstance {
                id: "eng-1".into(),
                target_id: "tgt-1".into(),
                engine: EngineKind::Postgres,
                major_version: "17".into(),
                image: "postgres:17".into(),
                container_name: "linf-postgres-17".into(),
                volume_name: "linf-pg17-data".into(),
                bind_address: "127.0.0.1".into(),
                host_port: 5432,
                console_port: None,
                admin_user: "linf_admin".into(),
                credential_ref: "engine:eng-1".into(),
                managed: true,
                created_at: Utc::now(),
            },
            target: target(remote),
            stats: DatabaseStats::default(),
            tunnel: None,
        }
    }

    #[test]
    fn file_name_carries_database_and_utc_stamp() {
        let at = Utc.with_ymd_and_hms(2026, 8, 31, 3, 4, 5).unwrap();
        assert_eq!(
            backup_file_name("letsbid_dev", at, BackupFormat::Custom),
            "letsbid_dev-20260831-030405.dump"
        );
        assert_eq!(
            backup_file_name("letsbid_dev", at, BackupFormat::Plain),
            "letsbid_dev-20260831-030405.sql"
        );
    }

    #[test]
    fn concurrent_reservations_do_not_delete_each_others_files() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut first = reserve_backup(dir.path(), "backup.dump").unwrap();
        first.file.write_all(b"first backup").unwrap();
        let first_path = first.path.clone();
        let second = reserve_backup(dir.path(), "backup.dump").unwrap();
        assert_ne!(first.path, second.path);
        drop(second);
        assert_eq!(std::fs::read(&first_path).unwrap(), b"first backup");
    }

    #[test]
    fn detect_format_by_extension() {
        assert_eq!(
            detect_format(Path::new("/nowhere/letsbid.sql")),
            BackupFormat::Plain
        );
        assert_eq!(
            detect_format(Path::new("/nowhere/letsbid.dump")),
            BackupFormat::Custom
        );
        assert_eq!(
            detect_format(Path::new("/nowhere/letsbid.DUMP")),
            BackupFormat::Custom
        );
        assert_eq!(
            detect_format(Path::new("/nowhere/letsbid")),
            BackupFormat::Plain
        );
    }

    #[test]
    fn detect_format_by_magic_beats_the_extension() {
        let dir = tempfile::tempdir().unwrap();

        // A custom archive that someone renamed to `.sql`.
        let renamed = dir.path().join("renamed.sql");
        std::fs::write(&renamed, b"PGDMP\x01\x0e\x00").unwrap();
        assert_eq!(detect_format(&renamed), BackupFormat::Custom);

        // Real SQL text named `.dump` still has no header, so the extension
        // decides — the header can only ever prove `Custom`.
        let text = dir.path().join("script.sql");
        std::fs::write(&text, b"-- dumped by pg_dump\nCREATE TABLE t();\n").unwrap();
        assert_eq!(detect_format(&text), BackupFormat::Plain);

        // Too short to hold a header.
        let tiny = dir.path().join("tiny.sql");
        std::fs::write(&tiny, b"PG").unwrap();
        assert_eq!(detect_format(&tiny), BackupFormat::Plain);
    }

    #[test]
    fn run_plan_streams_remote_dumps_to_a_local_file() {
        let mut v = view_of(true);
        v.stats.size_bytes = Some(251_658_240);
        let plan = run_plan(
            &v,
            Path::new("/backups/letsbid_dev-20260831-030405.dump"),
            BackupFormat::Custom,
            0,
        );
        assert!(!plan.is_destructive());
        assert_eq!(plan.steps.len(), 4);
        let rendered = plan.render();
        assert!(
            rendered.contains("pg_dump 실행 (custom 형식)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("/backups/letsbid_dev-20260831-030405.dump (0600)"),
            "{rendered}"
        );
        assert!(rendered.contains("SHA-256"), "{rendered}");
        assert!(rendered.contains("SSH 스트림"), "{rendered}");
        assert!(rendered.contains("약 240 MB"), "{rendered}");
    }

    #[test]
    fn restore_plan_with_overwrite_is_destructive_and_says_so() {
        let plan = restore_plan(
            Path::new("/backups/letsbid_dev-20260831-030405.dump"),
            1024,
            BackupFormat::Custom,
            &view_of(false),
            true,
            true,
            true,
        );
        assert!(plan.is_destructive());
        assert_eq!(plan.steps.len(), 4);
        assert_eq!(plan.steps[1].kind, StepKind::Destroy);
        let rendered = plan.render();
        assert!(rendered.contains("기존 데이터를 덮어씁니다"), "{rendered}");
        assert!(rendered.contains("DB 전체가 교체됩니다"), "{rendered}");
        assert!(rendered.contains("별도 이름으로 보존"), "{rendered}");
        assert!(rendered.contains("pg_restore 실행"), "{rendered}");
        assert!(rendered.contains("소유권을 letsbid_user"), "{rendered}");
    }

    #[test]
    fn restore_plan_without_overwrite_warns_it_will_be_refused() {
        let plan = restore_plan(
            Path::new("/backups/x.dump"),
            1024,
            BackupFormat::Custom,
            &view_of(false),
            false,
            true,
            true,
        );
        assert!(!plan.is_destructive());
        let rendered = plan.render();
        assert!(rendered.contains("복원이 거부됩니다"), "{rendered}");
    }

    #[test]
    fn restore_plan_into_an_empty_database_loses_nothing() {
        let plan = restore_plan(
            Path::new("/backups/x.sql"),
            1024,
            BackupFormat::Plain,
            &view_of(false),
            false,
            true,
            false,
        );
        assert!(!plan.is_destructive());
        assert_eq!(plan.steps[1].kind, StepKind::Reuse);
        let rendered = plan.render();
        assert!(
            rendered.contains("덮어써지는 데이터가 없습니다"),
            "{rendered}"
        );
        assert!(rendered.contains("psql 실행"), "{rendered}");
    }

    #[tokio::test]
    async fn sha256_matches_the_reference_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.bin");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).await.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn sha256_reads_files_larger_than_one_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let payload = vec![7u8; CHUNK * 2 + 13];
        std::fs::write(&path, &payload).unwrap();
        let expected: String = Sha256::digest(&payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(sha256_file(&path).await.unwrap(), expected);
    }

    #[test]
    fn dumps_are_created_unreadable_to_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.dump");
        let _file = create_private(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        // Creating over an existing file is refused.
        assert!(create_private(&path).is_err());
    }

    #[tokio::test]
    async fn completed_dump_survives_missing_source_database_metadata() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut reserved = reserve_backup(dir.path(), "backup.sql").unwrap();
        reserved.file.write_all(b"SELECT 1;\n").unwrap();
        let path = reserved.path.clone();
        let mut hasher = Sha256::new();
        hasher.update(b"SELECT 1;\n");
        let mut record = BackupRecord {
            id: "backup-1".into(),
            resource_id: "db-1".into(),
            resource_kind: ResourceKind::Database,
            storage_location: dir.path().display().to_string(),
            file_name: "backup.sql".into(),
            format: BackupFormat::Plain,
            size: 10,
            checksum: hex_digest(hasher),
            status: BackupStatus::Running,
            created_at: Utc::now(),
        };
        let store = Store::open_in_memory().unwrap();
        store.insert_backup(&record).unwrap();
        // No database row exists: updating last_backup_at will fail.
        finish_backup(
            &store,
            &view_of(false),
            &mut reserved,
            &mut record,
            &Reporter::silent(),
        )
        .unwrap();
        drop(reserved);
        assert_eq!(std::fs::read(&path).unwrap(), b"SELECT 1;\n");
        assert_eq!(
            store.find_backup("backup-1").unwrap().unwrap().status,
            BackupStatus::Ok
        );
        assert!(prepare_restore(&store, &path).await.is_ok());
    }

    #[test]
    fn completed_dump_survives_backup_record_write_failure() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.sqlite");
        let store = Store::open(&db_path).unwrap();
        let mut reserved = reserve_backup(dir.path(), "backup.sql").unwrap();
        reserved.file.write_all(b"SELECT 1;\n").unwrap();
        let path = reserved.path.clone();
        let mut record = BackupRecord {
            id: "backup-1".into(),
            resource_id: "db-1".into(),
            resource_kind: ResourceKind::Database,
            storage_location: dir.path().display().to_string(),
            file_name: "backup.sql".into(),
            format: BackupFormat::Plain,
            size: 10,
            checksum: "completed".into(),
            status: BackupStatus::Running,
            created_at: Utc::now(),
        };
        store.insert_backup(&record).unwrap();
        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_backup BEFORE INSERT ON backups \
             BEGIN SELECT RAISE(ABORT, 'disk failure'); END;",
            )
            .unwrap();
        drop(connection);
        assert!(finish_backup(
            &store,
            &view_of(false),
            &mut reserved,
            &mut record,
            &Reporter::silent()
        )
        .is_err());
        drop(reserved);
        assert_eq!(std::fs::read(path).unwrap(), b"SELECT 1;\n");
    }

    #[cfg(unix)]
    #[test]
    fn failed_backup_does_not_unlink_a_replacement_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut reserved = reserve_backup(dir.path(), "backup.sql").unwrap();
        reserved.file.write_all(b"partial").unwrap();
        let path = reserved.path.clone();
        let moved = dir.path().join("partial.sql");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"other backup").unwrap();
        drop(reserved);
        assert_eq!(std::fs::read(&path).unwrap(), b"other backup");
        assert_eq!(std::fs::read(&moved).unwrap(), b"partial");
    }

    #[tokio::test]
    async fn restore_rejects_empty_and_invalid_archive_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let sql = dir.path().join("empty.sql");
        std::fs::write(&sql, b"").unwrap();
        assert!(prepare_restore(&store, &sql).await.is_err());
        std::fs::write(&sql, b" \n\t").unwrap();
        assert!(prepare_restore(&store, &sql).await.is_err());
        std::fs::write(
            &sql,
            b"-- comment\n/* outer /* inner */ end */\n\\restrict token\n",
        )
        .unwrap();
        assert!(prepare_restore(&store, &sql).await.is_err());
        std::fs::write(
            &sql,
            b"-- comment\n\\restrict token\nSELECT 1;\n\\unrestrict token\n",
        )
        .unwrap();
        assert!(prepare_restore(&store, &sql).await.is_ok());
        let archive = dir.path().join("bad.dump");
        std::fs::write(&archive, b"not a pg_dump archive").unwrap();
        assert!(prepare_restore(&store, &archive).await.is_err());
    }

    #[tokio::test]
    async fn restore_rejects_incomplete_and_corrupt_recorded_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.sql");
        let payload = b"SELECT 42;\n";
        std::fs::write(&path, payload).unwrap();
        let store = Store::open_in_memory().unwrap();
        let mut hasher = Sha256::new();
        hasher.update(payload);
        let mut record = BackupRecord {
            id: "backup-1".into(),
            resource_id: "db-1".into(),
            resource_kind: ResourceKind::Database,
            storage_location: dir.path().display().to_string(),
            file_name: "backup.sql".into(),
            format: BackupFormat::Plain,
            size: payload.len() as u64,
            checksum: hex_digest(hasher),
            status: BackupStatus::Running,
            created_at: Utc::now(),
        };
        store.insert_backup(&record).unwrap();
        assert!(prepare_restore(&store, &path).await.is_err());
        record.status = BackupStatus::Failed;
        store.insert_backup(&record).unwrap();
        assert!(prepare_restore(&store, &path).await.is_err());
        record.status = BackupStatus::Ok;
        store.insert_backup(&record).unwrap();
        assert!(prepare_restore(&store, &path).await.unwrap().recorded);
        std::fs::write(&path, b"SELECT 99;\n").unwrap();
        assert!(prepare_restore(&store, &path).await.is_err());
    }

    #[tokio::test]
    async fn restore_rejects_a_file_still_being_written() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut reserved = reserve_backup(dir.path(), "backup.sql").unwrap();
        reserved.file.write_all(b"SELECT 1;\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        assert!(prepare_restore(&store, &reserved.path).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_or_changed_restore_preserves_the_original_database() {
        use crate::core::model::Origin;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("backup.dump");
        let original = dir.path().join("original");
        let previous = dir.path().join("previous");
        let staging = dir.path().join("staging");
        let fail = dir.path().join("fail");
        let program = dir.path().join("docker");
        let quote = |p: &Path| util::shell_quote(&p.display().to_string());
        let script = format!(
            r#"#!/bin/sh
case " $* " in
  *" pg_restore "*) cat >/dev/null; [ ! -f {fail} ] || exit 1 ;;
  *" psql "*)
    sql=$(cat)
    case "$sql" in
      *"SELECT oid FROM pg_database"*) printf '42\n' ;;
      *"CREATE DATABASE "*) printf restored > {staging} ;;
      *"DROP DATABASE IF EXISTS "*) rm -f {staging} ;;
      *"ALTER DATABASE \"letsbid_dev\" RENAME TO "*)
        mv {original} {previous}; mv {staging} {original} ;;
    esac ;;
esac
"#,
            fail = quote(&fail),
            staging = quote(&staging),
            original = quote(&original),
            previous = quote(&previous),
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&original, b"original rows").unwrap();
        std::fs::write(&source_path, b"PGDMP-original").unwrap();
        std::fs::write(&fail, b"fail").unwrap();
        let store = Store::open_in_memory().unwrap();
        let x = Executor::Local {
            docker: program.display().to_string(),
        };
        let view = view_of(false);
        let reporter = Reporter::silent();
        let cancel = Cancel::new();

        let source = prepare_restore(&store, &source_path).await.unwrap();
        let mut activity =
            Activity::start(&store, Origin::Cli, "backup", "restore", "test").unwrap();
        assert!(
            restore_inner(&x, source, &view, true, &reporter, &cancel, &mut activity)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&original).unwrap(), b"original rows");
        assert!(!staging.exists());
        assert!(!previous.exists());

        std::fs::remove_file(&fail).unwrap();
        let source = prepare_restore(&store, &source_path).await.unwrap();
        std::fs::write(&source_path, b"PGDMP-modified").unwrap();
        assert!(
            restore_inner(&x, source, &view, true, &reporter, &cancel, &mut activity)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&original).unwrap(), b"original rows");
        assert!(!staging.exists());
        assert!(!previous.exists());

        let source = prepare_restore(&store, &source_path).await.unwrap();
        let saved = restore_inner(&x, source, &view, true, &reporter, &cancel, &mut activity)
            .await
            .unwrap()
            .unwrap();
        assert!(saved.starts_with("linf_previous_"));
        assert_eq!(std::fs::read(&previous).unwrap(), b"original rows");
        assert_eq!(std::fs::read(&original).unwrap(), b"restored");
    }
}
