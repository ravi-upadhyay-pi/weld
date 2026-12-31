/// Returns true when `path` matches segment-aware glob `pattern` supporting `*`, `**`, `?`, and dir prefixes.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let is_dir_prefix = pattern.ends_with('/');
    let mut pat_segs: Vec<&str> = pattern
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    if is_dir_prefix {
        if pat_segs.is_empty() {
            return true;
        }
        pat_segs.push("**");
    }
    let path_segs: Vec<Vec<char>> = path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.chars().collect())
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
            let pat_chars: Vec<char> = pat_seg.chars().collect();
            for j in 1..=path_segs.len() {
                next[j] = dp[j - 1] && match_segment(&pat_chars, &path_segs[j - 1]);
            }
        }
        dp = next;
    }
    dp[path_segs.len()]
}

fn match_segment(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == '?') {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == '*' {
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
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}
