
const TASK_USAGE_FILE: &str = include_str!("../../../../go/client/internal/commandhelp/task_usage.txt");

/// The text between `## <name>` and the next marker, with no trailing newline.
pub fn section(name: &str) -> &'static str {
    let marker = format!("\n## {name}\n");
    let at = TASK_USAGE_FILE
        .find(&marker)
        .unwrap_or_else(|| panic!("task_usage.txt holds no {name} section"))
        + marker.len();
    let rest = &TASK_USAGE_FILE[at..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    rest[..end].trim_end_matches('\n')
}
