//! Safe migration of the ArcaNet data directory and config update.

use anyhow::{bail, Context, Result};
use arcanet_config::Config;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub from: Option<PathBuf>,
    pub to: PathBuf,
    pub keep_source: bool,
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct TreeStats {
    files: u64,
    dirs: u64,
    bytes: u64,
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("无法读取当前工作目录")?
        .join(path))
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn normalized(path: &Path) -> Result<PathBuf> {
    let path = absolute_path(path)?;
    if path.exists() {
        return Ok(strip_windows_verbatim(
            path.canonicalize().context("解析路径失败")?,
        ));
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent = if parent.exists() {
            strip_windows_verbatim(
                parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf()),
            )
        } else {
            normalized(parent).unwrap_or_else(|_| parent.to_path_buf())
        };
        return Ok(parent.join(name));
    }
    Ok(path)
}

fn scan_tree(root: &Path) -> Result<TreeStats> {
    let mut stats = TreeStats::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("读取目录失败: {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                stats.dirs += 1;
                stack.push(path);
            } else if meta.is_file() {
                stats.files += 1;
                stats.bytes += meta.len();
            } else {
                bail!("遇到不支持的符号链接/特殊文件: {}", path.display());
            }
        }
    }
    Ok(stats)
}

fn copy_tree(source: &Path, destination: &Path) -> Result<TreeStats> {
    let mut stats = TreeStats::default();
    fs::create_dir_all(destination)?;
    let mut stack = vec![(source.to_path_buf(), destination.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        for entry in fs::read_dir(&src_dir)
            .with_context(|| format!("读取目录失败: {}", src_dir.display()))?
        {
            let entry = entry?;
            let src = entry.path();
            let dst = dst_dir.join(entry.file_name());
            let meta = fs::symlink_metadata(&src)?;
            if meta.is_dir() {
                fs::create_dir_all(&dst)
                    .with_context(|| format!("创建目录失败: {}", dst.display()))?;
                stats.dirs += 1;
                stack.push((src, dst));
            } else if meta.is_file() {
                let copied = fs::copy(&src, &dst).with_context(|| {
                    format!("复制文件失败: {} -> {}", src.display(), dst.display())
                })?;
                stats.files += 1;
                stats.bytes += copied;
            } else {
                bail!("遇到不支持的符号链接/特殊文件: {}", src.display());
            }
        }
    }
    Ok(stats)
}

fn verify_tree(source: &Path, destination: &Path) -> Result<TreeStats> {
    let mut stats = TreeStats::default();
    let mut stack = vec![(source.to_path_buf(), destination.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        for entry in fs::read_dir(&src_dir)
            .with_context(|| format!("读取目录失败: {}", src_dir.display()))?
        {
            let entry = entry?;
            let src = entry.path();
            let dst = dst_dir.join(entry.file_name());
            let meta = fs::symlink_metadata(&src)?;
            if meta.is_dir() {
                if !dst.is_dir() {
                    bail!("目标目录缺失: {}", dst.display());
                }
                stats.dirs += 1;
                stack.push((src, dst));
            } else if meta.is_file() {
                let dst_meta = fs::metadata(&dst)
                    .with_context(|| format!("目标文件缺失: {}", dst.display()))?;
                if dst_meta.len() != meta.len() {
                    bail!(
                        "文件大小不一致: {}（源 {}，目标 {}）",
                        src.display(),
                        meta.len(),
                        dst_meta.len()
                    );
                }
                let mut a = fs::File::open(&src)?;
                let mut b = fs::File::open(&dst)?;
                let mut buf_a = vec![0u8; 1024 * 1024];
                let mut buf_b = vec![0u8; 1024 * 1024];
                loop {
                    let na = a.read(&mut buf_a)?;
                    let nb = b.read(&mut buf_b)?;
                    if na == 0 && nb == 0 {
                        break;
                    }
                    if na != nb || buf_a[..na] != buf_b[..nb] {
                        bail!("文件内容校验失败: {}", src.display());
                    }
                }
                stats.files += 1;
                stats.bytes += meta.len();
            }
        }
    }
    Ok(stats)
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut index = 0;
    while value >= 1024.0 && index + 1 < UNITS.len() {
        value /= 1024.0;
        index += 1;
    }
    format!("{value:.2} {}", UNITS[index])
}

/// Migrate the data directory and update `config.identity.data_dir`.
pub fn run_migrate(
    config: &mut Config,
    config_path: &Path,
    options: &MigrateOptions,
) -> Result<()> {
    let source = match &options.from {
        Some(from) => absolute_path(from)?,
        None => absolute_path(&config.identity.data_dir)?,
    };
    let target = absolute_path(&options.to)?;
    if !source.is_dir() {
        bail!("源数据目录不存在或不是目录: {}", source.display());
    }
    if source == target {
        bail!("源目录与目标目录相同: {}", source.display());
    }
    let source_norm = normalized(&source)?;
    let target_norm = normalized(&target)?;
    if source_norm == target_norm {
        bail!("源目录与目标目录相同: {}", source.display());
    }
    if target_norm.starts_with(&source_norm) {
        bail!(
            "目标目录不能位于源目录内部: {} -> {}",
            source.display(),
            target.display()
        );
    }
    if target_norm.exists() {
        let mut entries = fs::read_dir(&target_norm)?;
        if entries.next().is_some() {
            bail!(
                "目标目录已存在且非空，拒绝覆盖: {}（请先确认并清空或选择新目录）",
                target_norm.display()
            );
        }
    }

    let stats = scan_tree(&source)?;
    println!(
        "源数据目录: {}（{} 个文件，{} 个目录，{}）",
        source.display(),
        stats.files,
        stats.dirs,
        human_bytes(stats.bytes)
    );
    println!("目标数据目录: {}", target_norm.display());
    if options.dry_run {
        println!("[dry-run] 未复制文件、未修改配置");
        return Ok(());
    }

    let parent = target_norm
        .parent()
        .context("目标目录缺少父目录")?
        .to_path_buf();
    fs::create_dir_all(&parent).context("创建目标父目录失败")?;
    let name = target_norm
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("arcanet-data");
    let staging = parent.join(format!(".{name}.migrating-{}", std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    let result = (|| -> Result<()> {
        println!("[Migrate] 正在复制到临时目录 {} ...", staging.display());
        copy_tree(&source, &staging)?;
        println!("[Migrate] 正在逐文件校验...");
        let verified = verify_tree(&source, &staging)?;
        if verified.files != stats.files || verified.bytes != stats.bytes {
            bail!(
                "校验数量不一致: 源 {} 个文件/{}，目标 {} 个文件/{}",
                stats.files,
                human_bytes(stats.bytes),
                verified.files,
                human_bytes(verified.bytes)
            );
        }
        if target_norm.exists() {
            fs::remove_dir(&target_norm).ok();
        }
        fs::rename(&staging, &target_norm).context("将临时目录切换到目标路径失败")?;
        let previous_dir = config.identity.data_dir.clone();
        config.identity.data_dir = target_norm.clone();
        if let Err(e) = config.save(config_path) {
            config.identity.data_dir = previous_dir;
            let _ = fs::remove_dir_all(&target_norm);
            return Err(e).context("保存配置失败，已回滚目标目录");
        }
        println!(
            "[Migrate] 配置已更新: identity.data_dir = {}",
            target_norm.display()
        );
        if options.keep_source {
            println!("[Migrate] 已保留源目录: {}", source.display());
        } else {
            println!("[Migrate] 正在删除源目录: {} ...", source.display());
            if let Err(e) = fs::remove_dir_all(&source) {
                println!(
                    "警告：配置已指向新目录，但删除旧目录失败（请手动清理）: {}: {e}",
                    source.display()
                );
            } else {
                println!("[Migrate] 已删除源目录: {}", source.display());
            }
        }
        println!(
            "[Migrate] 完成: {} 个文件，{}，配置: {}",
            stats.files,
            human_bytes(stats.bytes),
            config_path.display()
        );
        Ok(())
    })();
    if result.is_err() && staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_data_dir_updates_config_and_removes_source() {
        let base =
            std::env::temp_dir().join(format!("arcanet-migrate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("old");
        let target = base.join("new");
        fs::create_dir_all(source.join("vault/aa")).unwrap();
        fs::write(source.join("identity.key"), b"secret-key").unwrap();
        fs::write(source.join("vault/aa/chunk"), b"chunk-data").unwrap();
        let mut config = Config::default();
        config.identity.data_dir = source.clone();
        let config_path = base.join("config.toml");
        config.save(&config_path).unwrap();

        run_migrate(
            &mut config,
            &config_path,
            &MigrateOptions {
                from: None,
                to: target.clone(),
                keep_source: false,
                dry_run: false,
            },
        )
        .unwrap();

        assert!(!source.exists());
        assert_eq!(
            fs::read(target.join("identity.key")).unwrap(),
            b"secret-key"
        );
        assert_eq!(
            fs::read(target.join("vault/aa/chunk")).unwrap(),
            b"chunk-data"
        );
        let (loaded, _) = Config::load(Some(&config_path)).unwrap();
        assert_eq!(loaded.identity.data_dir, target);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_non_empty_target() {
        let base =
            std::env::temp_dir().join(format!("arcanet-migrate-test2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("old");
        let target = base.join("new");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), b"x").unwrap();
        let mut config = Config::default();
        config.identity.data_dir = source;
        let config_path = base.join("config.toml");
        config.save(&config_path).unwrap();
        assert!(run_migrate(
            &mut config,
            &config_path,
            &MigrateOptions {
                from: None,
                to: target,
                keep_source: false,
                dry_run: false,
            },
        )
        .is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
