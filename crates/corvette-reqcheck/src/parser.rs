use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ReqCheckError;

/// Parsed domain epic containing child requirements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicSpec {
    /// Epic identifier (e.g. `EPIC-01`).
    pub id: String,
    /// Epic title.
    pub title: String,
    /// Domain label (e.g. `domain:foundation`).
    pub domain_label: String,
    /// Primary milestone (`M0`..`M8`).
    pub primary_milestone: String,
    /// Epic summary text.
    pub summary: String,
    /// Source markdown file path.
    pub source_file: String,
    /// Child requirements defined under this epic.
    pub requirements: Vec<RequirementSpec>,
}

/// Parsed requirement specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementSpec {
    /// Requirement identifier (e.g. `REQ-FND-001`).
    pub id: String,
    /// Parent epic identifier.
    pub epic_id: String,
    /// Requirement title.
    pub title: String,
    /// Priority (`P0`..`P3`).
    pub priority: String,
    /// Target milestone (`M0`..`M8`).
    pub milestone: String,
    /// Issue labels.
    pub labels: Vec<String>,
    /// Upstream Frigate reference.
    pub upstream_reference: String,
    /// Elastic hardware behaviour description.
    pub elastic_hardware: String,
    /// Security constraints description.
    pub security_constraints: String,
    /// Given/When/Then behavioural acceptance criteria.
    pub acceptance_criteria: Vec<String>,
    /// Source markdown file path.
    pub source_file: String,
}

/// Loads and validates all numbered epic markdown files (`NN-*.md`) in `req_dir`.
pub fn load_epics(req_dir: &Path) -> Result<Vec<EpicSpec>, ReqCheckError> {
    let mut files = collect_epic_files(req_dir)?;
    files.sort();
    if files.is_empty() {
        return Err(ReqCheckError::NoEpicsFound(req_dir.display().to_string()));
    }

    let mut epics = Vec::with_capacity(files.len());
    let mut seen_epics = BTreeSet::new();
    let mut seen_reqs = BTreeSet::new();

    for path in files {
        let content = fs::read_to_string(&path).map_err(|e| ReqCheckError::Io(e.to_string()))?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown.md")
            .to_owned();
        let epic = parse_epic_file(&file_name, &content)?;
        if !seen_epics.insert(epic.id.clone()) {
            return Err(ReqCheckError::DuplicateId(epic.id));
        }
        for req in &epic.requirements {
            if !seen_reqs.insert(req.id.clone()) {
                return Err(ReqCheckError::DuplicateId(req.id.clone()));
            }
        }
        epics.push(epic);
    }
    Ok(epics)
}

fn collect_epic_files(req_dir: &Path) -> Result<Vec<PathBuf>, ReqCheckError> {
    let entries = fs::read_dir(req_dir).map_err(|e| ReqCheckError::Io(e.to_string()))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| ReqCheckError::Io(e.to_string()))?;
        let path = entry.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && is_numbered_epic_filename(name)
        {
            files.push(path);
        }
    }
    Ok(files)
}

fn is_numbered_epic_filename(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 6
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b'-'
        && name.ends_with(".md")
}

fn parse_epic_file(file: &str, content: &str) -> Result<EpicSpec, ReqCheckError> {
    let mut sections = content.split("\n## ");
    let header = sections.next().unwrap_or_default();
    let mut epic = parse_epic_header(file, header)?;

    for req_block in sections {
        let req = parse_requirement_block(file, &epic.id, req_block)?;
        epic.requirements.push(req);
    }
    if epic.requirements.is_empty() {
        return Err(spec_err(file, "epic must contain at least one requirement"));
    }
    Ok(epic)
}

fn parse_epic_header(file: &str, header: &str) -> Result<EpicSpec, ReqCheckError> {
    let mut lines = header.lines();
    let title_line = lines.next().unwrap_or_default().trim();
    let Some(rest) = title_line.strip_prefix("# ") else {
        return Err(spec_err(file, "missing '# EPIC-NN: <Title>' heading"));
    };
    let Some((id, title)) = rest.split_once(": ") else {
        return Err(spec_err(file, "epic heading must be '# EPIC-NN: <Title>'"));
    };
    if !is_valid_epic_id(id.trim()) {
        return Err(spec_err(file, &format!("invalid epic id '{id}'")));
    }

    let domain_label = extract_field(file, header, "**Domain Label:**")?;
    let primary_milestone = extract_field(file, header, "**Primary Milestone:**")?;
    let summary = extract_field(file, header, "**Summary:**")?;
    validate_milestone(file, &primary_milestone)?;

    Ok(EpicSpec {
        id: id.trim().to_owned(),
        title: title.trim().to_owned(),
        domain_label,
        primary_milestone,
        summary,
        source_file: file.to_owned(),
        requirements: Vec::new(),
    })
}

fn parse_requirement_block(
    file: &str,
    epic_id: &str,
    block: &str,
) -> Result<RequirementSpec, ReqCheckError> {
    let first_line = block.lines().next().unwrap_or_default().trim();
    let Some((id, title)) = first_line.split_once(": ") else {
        return Err(spec_err(
            file,
            "requirement heading must be '## REQ-XXX-NNN: <Title>'",
        ));
    };
    let id = id.trim();
    if !is_valid_req_id(id) {
        return Err(spec_err(file, &format!("invalid requirement id '{id}'")));
    }

    let priority = extract_field(file, block, "**Priority:**")?;
    validate_priority(file, &priority)?;
    let milestone = extract_field(file, block, "**Milestone:**")?;
    validate_milestone(file, &milestone)?;
    let labels_raw = extract_field(file, block, "**Labels:**")?;
    let labels = parse_labels(&labels_raw);
    if labels.is_empty() {
        return Err(spec_err(file, &format!("{id}: labels must not be empty")));
    }

    let upstream_reference = extract_field(file, block, "**Upstream Reference:**")?;
    let elastic_hardware = extract_field(file, block, "**Elastic Hardware Behaviour:**")?;
    let security_constraints = extract_field(file, block, "**Security Constraints:**")?;
    let acceptance_criteria = parse_acceptance_criteria(file, id, block)?;

    Ok(RequirementSpec {
        id: id.to_owned(),
        epic_id: epic_id.to_owned(),
        title: title.trim().to_owned(),
        priority,
        milestone,
        labels,
        upstream_reference,
        elastic_hardware,
        security_constraints,
        acceptance_criteria,
        source_file: file.to_owned(),
    })
}

fn parse_acceptance_criteria(
    file: &str,
    req_id: &str,
    block: &str,
) -> Result<Vec<String>, ReqCheckError> {
    let Some((_, criteria_part)) = block.split_once("### Behavioural Acceptance Criteria") else {
        return Err(spec_err(
            file,
            &format!("{req_id}: missing '### Behavioural Acceptance Criteria'"),
        ));
    };
    let criteria: Vec<String> = criteria_part
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("- **Given**"))
        .map(|l| l.trim_start_matches("- ").to_owned())
        .collect();
    if criteria.len() < 2 {
        return Err(spec_err(
            file,
            &format!("{req_id}: must include at least 2 Given/When/Then criteria"),
        ));
    }
    Ok(criteria)
}

fn extract_field(file: &str, block: &str, key: &str) -> Result<String, ReqCheckError> {
    for line in block.lines() {
        let trimmed = line.trim();
        if let Some(after) = trimmed.strip_prefix("- ").and_then(|s| s.strip_prefix(key)) {
            let value = after.trim().trim_matches('`').trim().to_owned();
            if !value.is_empty() {
                return Ok(value);
            }
        }
    }
    Err(spec_err(file, &format!("missing required field '{key}'")))
}

fn parse_labels(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|part| part.trim().trim_matches('`').trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn is_valid_epic_id(id: &str) -> bool {
    let Some(num) = id.strip_prefix("EPIC-") else {
        return false;
    };
    num.len() == 2 && num.bytes().all(|b| b.is_ascii_digit())
}

/// Validates requirement ID format `REQ-<2..=4 uppercase letters>-<3 digits>`.
pub(crate) fn is_valid_req_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("REQ-") else {
        return false;
    };
    let Some((domain, num)) = rest.split_once('-') else {
        return false;
    };
    (2..=4).contains(&domain.len())
        && domain.bytes().all(|b| b.is_ascii_uppercase())
        && num.len() == 3
        && num.bytes().all(|b| b.is_ascii_digit())
}

fn validate_priority(file: &str, priority: &str) -> Result<(), ReqCheckError> {
    if !matches!(priority, "P0" | "P1" | "P2" | "P3") {
        return Err(spec_err(file, &format!("invalid priority '{priority}'")));
    }
    Ok(())
}

fn validate_milestone(file: &str, milestone: &str) -> Result<(), ReqCheckError> {
    let valid = milestone
        .strip_prefix('M')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| n <= 8);
    if !valid {
        return Err(spec_err(file, &format!("invalid milestone '{milestone}'")));
    }
    Ok(())
}

fn spec_err(file: &str, message: &str) -> ReqCheckError {
    ReqCheckError::InvalidSpec {
        file: file.to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn valid_markdown() -> &'static str {
        r#"# EPIC-99: Sample Domain

- **Domain Label:** `domain:sample`
- **Primary Milestone:** `M0`
- **Summary:** Sample domain summary.

---

## REQ-SMP-001: First Sample Requirement

- **Priority:** `P0`
- **Milestone:** `M0`
- **Labels:** `domain:sample`, `security`
- **Upstream Reference:** `frigate/sample.py`
- **Elastic Hardware Behaviour:** Runs on legacy and modern CPUs.
- **Security Constraints:** Enforces strict bounds.

### Behavioural Acceptance Criteria
- **Given** a valid input, **When** processed, **Then** it succeeds.
- **Given** an invalid input, **When** processed, **Then** it fails safely.
"#
    }

    #[test]
    fn parses_valid_epic_and_requirement() {
        let epic = parse_epic_file("99-sample.md", valid_markdown()).expect("valid epic");
        assert_eq!(epic.id, "EPIC-99");
        assert_eq!(epic.requirements.len(), 1);
        assert_eq!(epic.requirements[0].id, "REQ-SMP-001");
        assert_eq!(
            epic.requirements[0].labels,
            vec!["domain:sample", "security"]
        );
    }

    #[test]
    fn rejects_invalid_headings_ids_milestones_and_criteria_counts() {
        assert!(parse_epic_file("bad.md", "No heading").is_err());
        assert!(parse_epic_file("bad.md", &valid_markdown().replace("EPIC-99", "EPIC-1")).is_err());
        assert!(
            parse_epic_file("bad.md", &valid_markdown().replace("EPIC-99", "OTHER-01")).is_err()
        );
        assert!(
            parse_epic_file("bad.md", &valid_markdown().replace("EPIC-99", "EPIC-123")).is_err()
        );
        assert!(
            parse_epic_file("bad.md", &valid_markdown().replace("EPIC-99", "EPIC-AA")).is_err()
        );

        assert!(is_numbered_epic_filename("01-core.md"));
        assert!(!is_numbered_epic_filename("01-.md"));
        assert!(!is_numbered_epic_filename("README.md"));
        assert!(!is_numbered_epic_filename("01xcore.md"));
        assert!(!is_numbered_epic_filename("01-core.txt"));

        let bad_req = valid_markdown().replace("REQ-SMP-001", "REQ-TOOLONG-01");
        assert!(parse_epic_file("bad.md", &bad_req).is_err());

        let bad_prio = valid_markdown().replace("`P0`", "`P9`");
        assert!(parse_epic_file("bad.md", &bad_prio).is_err());

        let bad_ms = valid_markdown().replace("- **Milestone:** `M0`", "- **Milestone:** `M9`");
        assert!(parse_epic_file("bad.md", &bad_ms).is_err());

        let one_crit = valid_markdown().replace("- **Given** an invalid input", "note");
        assert!(parse_epic_file("bad.md", &one_crit).is_err());
    }
}
