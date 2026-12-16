//! Delete the source branches of merged requests.
//!
//! The train lands by pushing the target, and the forge marks a request merged afterwards. A branch
//! deleted before that leaves the request closed, not merged, so nothing deletes a branch at landing;
//! this removes it once the merge is recorded. A branch that moved after the merge, or that an open
//! request uses, is left alone. On Forgejo the merged commit is read from refs/pull/N/head: while the
//! branch exists, the request's own head.sha follows the branch.
use crate::config::{ForgeKind, Train};
use crate::forge::Forge;
use crate::http::Http;
use crate::util::{encode, now, other, Result};

/// `YYYY-MM-DDTHH:MM:SSZ` (the days-to-civil conversion of the proleptic Gregorian calendar).
pub fn iso(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86400) + 719_468, seconds.rem_euclid(86400));
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

/// (deleted, kept because the head moved).
pub fn sweep(train: &Train, days: i64, dry_run: bool) -> Result<(usize, usize)> {
    let cfg = &train.cfg;
    let gitlab = cfg.forge == ForgeKind::GitLab;
    let token = std::fs::read_to_string(&train.token_file)?.trim().to_owned();
    let forge = Forge::new(cfg.clone(), token, Http { follow: true, ca: None });
    let api = |method: &str, path: &str| forge.call(method, &format!("{}{path}", forge.project()), None);
    let cutoff = iso(now() - days * 86400);
    let (mut deleted, mut kept) = (0, 0);
    // Listed in full first: deleting while paging must not shift what a later page holds.
    let mut merged = vec![];
    'pages: for page in 1.. {
        let (path, size) = if gitlab {
            let target = encode(&cfg.target_branch, false);
            (format!("/merge_requests?state=merged&target_branch={target}&updated_after={cutoff}&per_page=100&page={page}"), 100)
        } else {
            (format!("/pulls?state=closed&sort=recentupdate&limit=50&page={page}"), 50)
        };
        let (status, body) = api("GET", &path)?;
        let rows = body.as_array().filter(|_| status == 200);
        let rows = rows.ok_or_else(|| other(format!("listing merged requests failed: HTTP {status}")))?;
        for pr in rows {
            if gitlab {
                if pr["source_project_id"] == pr["target_project_id"] {
                    merged.push((pr["iid"].clone(), pr["source_branch"].clone(), pr["sha"].clone()));
                }
            } else if pr["updated_at"].as_str().unwrap_or("") < cutoff.as_str() {
                break 'pages;
            } else if pr["merged"] == true
                && pr["base"]["ref"] == cfg.target_branch.as_str()
                && pr["head"]["repo_id"] == pr["base"]["repo_id"]
            {
                merged.push((pr["number"].clone(), pr["head"]["ref"].clone(), pr["head"]["sha"].clone()));
            }
        }
        if rows.is_empty() || (gitlab && rows.len() < size) {
            break;
        }
    }
    // Branches an open request is from or into. GitLab keeps a merged request's `sha` as it was, and
    // is left as it was here.
    let mut in_use = std::collections::HashSet::new();
    for page in (1..).take_while(|_| !gitlab) {
        let (status, body) = api("GET", &format!("/pulls?state=open&limit=50&page={page}"))?;
        let rows = body.as_array().filter(|_| status == 200);
        let rows = rows.ok_or_else(|| other(format!("listing open requests failed: HTTP {status}")))?;
        for pr in rows {
            in_use.extend(pr["base"]["ref"].as_str().map(str::to_owned));
            if pr["head"]["repo_id"] == pr["base"]["repo_id"] {
                in_use.extend(pr["head"]["ref"].as_str().map(str::to_owned));
            }
        }
        if rows.is_empty() {
            break;
        }
    }
    for (number, name, sha) in merged {
        let Some(name) = name.as_str() else { continue };
        let path = if gitlab {
            format!("/repository/branches/{}", encode(name, false))
        } else {
            format!("/branches/{}", encode(name, true))
        };
        let (status, branch) = api("GET", &path)?;
        if status == 404 {
            continue;
        }
        if status != 200 {
            println!("#{number} {name}: branch lookup HTTP {status}, skipped");
            continue;
        }
        if branch["protected"] != false || branch["default"] == true || name == cfg.target_branch {
            continue;
        }
        if in_use.contains(name) {
            continue;
        }
        let sha = if gitlab {
            sha
        } else {
            let reference = format!("refs/pull/{number}/head");
            let (status, found) = api("GET", &format!("/git/{reference}"))?;
            let rows = found.as_array().map_or_else(|| std::slice::from_ref(&found), Vec::as_slice);
            match rows.iter().find(|r| status == 200 && r["ref"] == reference.as_str()) {
                Some(row) => row["object"]["sha"].clone(),
                None => {
                    println!("#{number} {name}: merged head unreadable, kept");
                    continue;
                }
            }
        };
        if branch["commit"]["id"] != sha {
            println!("#{number} {name}: head moved after merge, kept");
            kept += 1;
        } else if dry_run {
            println!("#{number} {name}: would delete");
        } else {
            let (status, _) = api("DELETE", &path)?;
            println!("#{number} {name}: delete HTTP {status}");
            deleted += usize::from(status == 204);
        }
    }
    println!("deleted {deleted}, kept {kept}");
    Ok((deleted, kept))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_cutoffs() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(951_827_696), "2000-02-29T12:34:56Z");
        assert_eq!(iso(1_798_761_599), "2026-12-31T23:59:59Z");
    }
}
