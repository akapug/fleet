
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}