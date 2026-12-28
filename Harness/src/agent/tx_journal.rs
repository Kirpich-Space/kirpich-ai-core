//! Журнал обратимых файловых транзакций (`FileTransactionJournal`).
//! Перед записью/патчем сохраняет снимок исходного содержимого (или пометку о создании нового файла),
//! а откат восстанавливает файлы строго через `WorkspaceGuard::atomic_write_no_follow` / `unlink_file_no_follow`.

use super::observability::now_epoch_ms;
use super::policy::WorkspaceGuard;
use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshotEntry {
    pub rel_path: String,
    pub existed_before: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransaction {
    pub tx_id: String,
    pub task_id: String,
    pub tool_name: String,
    pub timestamp_ms: u64,
    pub rolled_back: bool,
    pub entries: Vec<FileSnapshotEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReport {
    pub tx_id: String,
    pub restored_files: Vec<String>,
    pub deleted_new_files: Vec<String>,
}

pub struct FileTransactionJournal {
    journal_dir: PathBuf,
    snapshots_dir: PathBuf,
}

impl FileTransactionJournal {
    pub fn open(journal_dir: &Path) -> Result<Self> {
        let snapshots_dir = journal_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir)?;
        Ok(Self {
            journal_dir: journal_dir.to_path_buf(),
            snapshots_dir,
        })
    }

    fn index_path(&self) -> PathBuf {
        self.journal_dir.join("transactions.json")
    }

    pub fn list_transactions(&self) -> Vec<FileTransaction> {
        storage::load_json(&self.index_path()).unwrap_or_default()
    }

    fn save_transactions(&self, list: &[FileTransaction]) -> Result<()> {
        storage::save_json(&self.index_path(), &list)
    }

    /// Фиксирует снимки файлов ДО выполнения изменяющего инструмента и возвращает открытую транзакцию.
    pub fn begin(
        &self,
        guard: &WorkspaceGuard,
        task_id: &str,
        tool_name: &str,
        rel_paths: &[String],
    ) -> Result<FileTransaction> {
        let tx_id = format!("tx-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let mut entries = Vec::new();
        for (idx, rel) in rel_paths.iter().enumerate() {
            let norm = guard
                .relative_segments(rel, true)
                .map(|s| s.join("/"))
                .unwrap_or_else(|_| rel.clone());
            if let Ok((mut file, clean_rel)) = guard.open_read_no_follow(&norm) {
                let mut buf = Vec::new();
                let meta_len = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
                if meta_len <= MAX_SNAPSHOT_BYTES {
                    file.read_to_end(&mut buf)?;
                    let sha = sha256_hex(&buf);
                    let snap_name = format!("{tx_id}_{idx}.bin");
                    fs::write(self.snapshots_dir.join(&snap_name), &buf)?;
                    entries.push(FileSnapshotEntry {
                        rel_path: clean_rel,
                        existed_before: true,
                        prev_sha256: Some(sha),
                        snapshot_file: Some(snap_name),
                        new_sha256: None,
                    });
                } else {
                    let (_, sha) = guard.hash_file_no_follow(&clean_rel)?;
                    entries.push(FileSnapshotEntry {
                        rel_path: clean_rel,
                        existed_before: true,
                        prev_sha256: Some(sha),
                        snapshot_file: None,
                        new_sha256: None,
                    });
                }
            } else {
                entries.push(FileSnapshotEntry {
                    rel_path: norm,
                    existed_before: false,
                    prev_sha256: None,
                    snapshot_file: None,
                    new_sha256: None,
                });
            }
        }
        Ok(FileTransaction {
            tx_id,
            task_id: task_id.to_string(),
            tool_name: tool_name.to_string(),
            timestamp_ms: now_epoch_ms(),
            rolled_back: false,
            entries,
        })
    }

    /// Фиксирует транзакцию после успешного изменения файлов на диске.
    pub fn commit(
        &self,
        guard: &WorkspaceGuard,
        mut tx: FileTransaction,
    ) -> Result<FileTransaction> {
        for entry in &mut tx.entries {
            entry.new_sha256 = guard
                .hash_file_no_follow(&entry.rel_path)
                .ok()
                .map(|(_, sha)| sha);
        }
        let mut all = self.list_transactions();
        all.push(tx.clone());
        if all.len() > 200 {
            let drain_count = all.len() - 200;
            for old in all.drain(0..drain_count) {
                for e in old.entries {
                    if let Some(sf) = e.snapshot_file {
                        let _ = fs::remove_file(self.snapshots_dir.join(sf));
                    }
                }
            }
        }
        self.save_transactions(&all)?;
        Ok(tx)
    }

    /// Откатывает последнюю ещё не откаченную транзакцию.
    pub fn rollback_last(&self, guard: &WorkspaceGuard) -> Result<RollbackReport> {
        let all = self.list_transactions();
        let target = all
            .iter()
            .rev()
            .find(|t| !t.rolled_back)
            .map(|t| t.tx_id.clone())
            .context("Нет активных транзакций для отката")?;
        self.rollback_to(guard, &target)
    }

    /// Откатывает все транзакции начиная с `tx_id` (в обратном порядке, сохраняя консистентность).
    pub fn rollback_to(&self, guard: &WorkspaceGuard, tx_id: &str) -> Result<RollbackReport> {
        let mut all = self.list_transactions();
        let pos = all
            .iter()
            .position(|t| t.tx_id == tx_id)
            .with_context(|| format!("Транзакция «{tx_id}» не найдена"))?;
        let mut restored = Vec::new();
        let mut deleted = Vec::new();
        for tx in all[pos..].iter_mut().rev() {
            if tx.rolled_back {
                continue;
            }
            for entry in &tx.entries {
                if entry.existed_before {
                    let Some(snap_name) = entry.snapshot_file.as_deref() else {
                        bail!(
                            "Снимок для «{}» отсутствует (файл превышал лимит {MAX_SNAPSHOT_BYTES} байт)",
                            entry.rel_path
                        );
                    };
                    let bytes = fs::read(self.snapshots_dir.join(snap_name))
                        .with_context(|| format!("Не найден снимок {snap_name}"))?;
                    guard.atomic_write_no_follow(&entry.rel_path, &bytes)?;
                    if let Some(expected_sha) = &entry.prev_sha256 {
                        let (_, actual_sha) = guard.hash_file_no_follow(&entry.rel_path)?;
                        anyhow::ensure!(
                            actual_sha == *expected_sha,
                            "SHA-256 после отката «{}» не совпал с исходным",
                            entry.rel_path
                        );
                    }
                    restored.push(entry.rel_path.clone());
                } else if guard.unlink_file_no_follow(&entry.rel_path)? {
                    deleted.push(entry.rel_path.clone());
                }
            }
            tx.rolled_back = true;
        }
        self.save_transactions(&all)?;
        Ok(RollbackReport {
            tx_id: tx_id.to_string(),
            restored_files: restored,
            deleted_new_files: deleted,
        })
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_records_and_rolls_back_edits_and_new_files_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let jdir = dir.path().join("tx");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let guard = WorkspaceGuard::new(&ws).unwrap();
        let journal = FileTransactionJournal::open(&jdir).unwrap();

        let tx1 = journal
            .begin(
                &guard,
                "t1",
                "write_file",
                &["lib.rs".into(), "new_mod.rs".into()],
            )
            .unwrap();
        guard
            .atomic_write_no_follow("lib.rs", b"pub fn v() -> i32 { 99 }\n")
            .unwrap();
        guard
            .atomic_write_no_follow("new_mod.rs", b"pub fn created() {}\n")
            .unwrap();
        let committed = journal.commit(&guard, tx1).unwrap();
        assert_eq!(committed.entries.len(), 2);

        let report = journal.rollback_last(&guard).unwrap();
        assert_eq!(report.restored_files, vec!["lib.rs".to_string()]);
        assert_eq!(report.deleted_new_files, vec!["new_mod.rs".to_string()]);
        assert_eq!(
            fs::read_to_string(ws.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 1 }\n"
        );
        assert!(!ws.join("new_mod.rs").exists());
    }
}
