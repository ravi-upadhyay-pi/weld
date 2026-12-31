/// Returns true when `path` matches segment-aware glob `pattern` supporting `*`, `**`, `?`, and dir prefixes.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('/') {
        let norm_prefix = prefix.trim_matches('/');
        let norm_path = path.trim_matches('/');
        return norm_prefix.is_empty()
            || norm_path == norm_prefix
            || norm_path.starts_with(&format!("{norm_prefix}/"));
    }
    let pat_segs: Vec<&str> = pattern
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    let path_segs: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    let mut dp = vec![false; path_segs.len() + 1];
    dp[0] = true;
    for pat_seg in &pat_segs {
        let mut next = vec![false; path_segs.len() + 1];
        if *pat_seg == "**" {
            next[0] = dp[0];
            for j in 1..=path_segs.len() {
                next[j] = dp[j] || next[j - 1];
            }
        } else {
            for j in 1..=path_segs.len() {
                next[j] =
                    dp[j - 1] && match_segment(pat_seg.as_bytes(), path_segs[j - 1].as_bytes());
            }
        }
        dp = next;
    }
    dp[path_segs.len()]
}

fn match_segment(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == b'?') {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == b'*' {
            pi += 1;
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(saved_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = saved_pi;
            continue;
        }
        return false;
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}
