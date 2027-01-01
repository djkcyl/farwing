use super::Rule;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub(crate) struct Store(PathBuf);
impl Store {
    pub(crate) fn new(account: &str, device: &str) -> Result<Self> {
        crate::account::api::validate_device_id(device)?;
        ensure!(!account.is_empty(), "无法确定规则所属账号");
        Ok(Self(
            crate::storage::user_dir()?
                .join("port-mapping")
                .join(format!("{:x}", Sha256::digest(account.as_bytes())))
                .join(format!("{device}.json")),
        ))
    }
    pub(crate) fn load(&self) -> Result<Vec<Rule>> {
        let Some(bytes) = crate::storage::read_bounded(&self.0, 1_048_576)? else {
            return Ok(vec![]);
        };
        let rules: Vec<Rule> = serde_json::from_slice(&bytes).context("端口转发规则文件无效")?;
        validate(&rules)?;
        Ok(rules)
    }
    pub(crate) fn save(&self, rules: &[Rule]) -> Result<()> {
        validate(rules)?;
        let bytes = serde_json::to_vec_pretty(rules)?;
        crate::storage::atomic_write(&self.0, &bytes)
    }
}
fn validate(rules: &[Rule]) -> Result<()> {
    ensure!(rules.len() <= 256, "规则过多");
    let mut ids = std::collections::HashSet::new();
    for rule in rules {
        rule.validate()?;
        ensure!(ids.insert(rule.id), "规则编号重复");
    }
    Ok(())
}
