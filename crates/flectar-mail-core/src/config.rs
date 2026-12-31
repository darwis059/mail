use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Paths {
    /// Durable application state. Databases, raw mail, drafts, queues, and
    /// settings live here and must survive process death and cache eviction.
    pub data_dir: PathBuf,
    /// Reconstructable data such as downloaded attachment bodies and preview
    /// scratch files. Hosts may place this in an OS-managed cache directory.
    pub cache_dir: PathBuf,
}

impl Paths {
    /// Resolve desktop directories. Mobile hosts inject their sandbox paths
    /// through `Paths::new`; silently using the process working directory is
    /// never safe there.
    ///
    /// On Windows everything is in `data` beside the program, so the folder
    /// with the program can be moved or copied as a whole.
    #[cfg(windows)]
    pub fn default_dirs() -> crate::error::Result<Self> {
        Ok(Self::beside(&std::env::current_exe()?))
    }

    /// The directories of the program at `executable`, beside it.
    #[cfg(windows)]
    fn beside(executable: &std::path::Path) -> Self {
        let data = executable.with_file_name("data");
        let cache = data.join("cache");
        Self::new(data, cache)
    }

    #[cfg(all(desktop, not(windows)))]
    pub fn default_dirs() -> crate::error::Result<Self> {
        let data_root = dirs::data_dir().ok_or_else(|| {
            crate::error::CoreError::Other(
                "the operating system has no application data directory".into(),
            )
        })?;
        let cache_root = dirs::cache_dir().ok_or_else(|| {
            crate::error::CoreError::Other(
                "the operating system has no application cache directory".into(),
            )
        })?;
        Ok(Self::new(
            data_root.join("flectar-mail"),
            cache_root.join("flectar-mail"),
        ))
    }

    /// Where the log goes, by each system's own rules: with the state of XDG's
    /// base directories, which names logs, in the Library's Logs, which the
    /// Mac's Console reads, or on Windows with the rest of the app's data.
    #[cfg(desktop)]
    pub fn log_dir() -> Option<PathBuf> {
        if cfg!(target_os = "macos") {
            dirs::home_dir().map(|home| home.join("Library/Logs/Flectar Mail"))
        } else if cfg!(target_os = "windows") {
            Self::default_dirs()
                .ok()
                .map(|paths| paths.data_dir.join("logs"))
        } else {
            dirs::state_dir().map(|state| state.join("flectar-mail"))
        }
    }

    pub fn new(data_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache_dir,
        }
    }

    pub fn for_tests(root: &std::path::Path) -> Self {
        Self::new(root.to_path_buf(), root.join("cache"))
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join("flectar-mail.db")
    }

    /// Calendar data lives in its own SQLite database so large mailbox writes,
    /// FTS maintenance, and mail backfills never contend with calendar reads or
    /// sync bookkeeping.
    pub fn calendar_db_file(&self) -> PathBuf {
        self.data_dir.join("flectar-calendar.db")
    }

    pub fn files_db_file(&self) -> PathBuf {
        self.data_dir.join("flectar-files.db")
    }

    /// Which keyring service holds this profile's secrets, on desktops.
    pub fn keyring_file(&self) -> PathBuf {
        self.data_dir.join("keyring.json")
    }
    pub fn files_cache_dir(&self, account_id: i64) -> PathBuf {
        self.cache_dir.join("files").join(account_id.to_string())
    }
    pub fn files_staging_dir(&self, account_id: i64) -> PathBuf {
        self.data_dir
            .join("file_transfers")
            .join(account_id.to_string())
    }

    /// Small, reconstructable projection of the last visible mailbox page.
    /// The native shell may paint this before the databases finish opening;
    /// SQLite remains authoritative and replaces it during normal startup.
    pub fn warm_start_file(&self) -> PathBuf {
        self.cache_dir.join("warm-start-mailbox.json")
    }

    /// Superseded reconstructable caches that can be removed without reading.
    ///
    /// TODO(warm-start-v2-cleanup): After the first public release using the
    /// stable `warm-start-mailbox.json` filename has been superseded by a later
    /// release, remove this method, its startup cleanup loop, and the matching
    /// path test. Keeping it longer is harmless; removing it sooner only leaves
    /// the old, unread v2 cache orphaned on direct upgrades from older builds.
    pub fn obsolete_warm_start_files(&self) -> [PathBuf; 1] {
        [self.cache_dir.join("warm-start-mailbox-v2.json")]
    }

    /// Directory holding every account's [`Self::mail_dir`].
    pub fn mail_root(&self) -> PathBuf {
        self.data_dir.join("mail")
    }

    /// Directory for raw .eml files of one account.
    pub fn mail_dir(&self, account_id: i64) -> PathBuf {
        self.mail_root().join(account_id.to_string())
    }

    /// Directory for the raw messages being copied or moved to another
    /// account.
    pub fn transfers_dir(&self) -> PathBuf {
        self.data_dir.join("transfers")
    }

    /// Directory for extracted attachment files of all accounts.
    pub fn attachments_root(&self) -> PathBuf {
        self.cache_dir.join("attachments")
    }

    /// Directory for extracted attachment files.
    pub fn attachments_dir(&self, account_id: i64) -> PathBuf {
        self.attachments_root().join(account_id.to_string())
    }

    /// Directory for the files extracted of one draft. A save replaces the
    /// attachment rows of a draft while the composer still uses their files,
    /// thus the directory has the owner, see `draft_file_dirs`.
    pub fn draft_cache_dir(&self, account_id: i64, draft_id: i64) -> PathBuf {
        self.attachments_dir(account_id)
            .join("drafts")
            .join(draft_id.to_string())
    }

    /// Root for app-managed copies of outgoing (draft) attachments. Files
    /// picked in the composer are staged here so dispatch only ever reads
    /// files the app itself wrote, never an arbitrary caller-supplied path.
    pub fn draft_attachments_dir(&self) -> PathBuf {
        self.data_dir.join("draft_attachments")
    }

    /// Directory holding local embedding-model weights (`<models_dir>/<key>`).
    pub fn models_dir(&self) -> PathBuf {
        self.cache_dir.join("models")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.cache_dir.join("tmp")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        for directory in [
            &self.data_dir,
            &self.cache_dir,
            &self.mail_root(),
            &self.draft_attachments_dir(),
            &self.temp_dir(),
        ] {
            std::fs::create_dir_all(directory)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.data_dir, std::fs::Permissions::from_mode(0o700))?;
            std::fs::set_permissions(&self.cache_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_data_is_beside_the_program() {
        let paths = Paths::beside(std::path::Path::new(r"D:\Apps\Mail\flectar-mail.exe"));
        assert_eq!(
            paths.db_file(),
            std::path::Path::new(r"D:\Apps\Mail\data\flectar-mail.db")
        );
        assert_eq!(
            paths.temp_dir(),
            std::path::Path::new(r"D:\Apps\Mail\data\cache\tmp")
        );

        let folder = std::env::current_exe().unwrap().with_file_name("data");
        assert_eq!(Paths::default_dirs().unwrap().data_dir, folder);
        assert_eq!(Paths::log_dir().unwrap(), folder.join("logs"));
    }

    #[test]
    fn platform_paths_separate_durable_and_reconstructable_state() {
        let root = std::path::Path::new("/private/app");
        let paths = Paths::new(root.join("data"), root.join("cache"));

        assert_eq!(paths.db_file(), root.join("data/flectar-mail.db"));
        assert_eq!(
            paths.calendar_db_file(),
            root.join("data/flectar-calendar.db")
        );
        assert_eq!(
            paths.warm_start_file(),
            root.join("cache/warm-start-mailbox.json")
        );
        assert_eq!(
            paths.obsolete_warm_start_files(),
            [root.join("cache/warm-start-mailbox-v2.json")]
        );
        assert_eq!(paths.mail_dir(7), root.join("data/mail/7"));
        assert_eq!(
            paths.draft_attachments_dir(),
            root.join("data/draft_attachments")
        );
        assert_eq!(paths.attachments_dir(7), root.join("cache/attachments/7"));
        assert_eq!(
            paths.draft_cache_dir(7, 3),
            root.join("cache/attachments/7/drafts/3")
        );
        assert_eq!(paths.temp_dir(), root.join("cache/tmp"));
    }
}
