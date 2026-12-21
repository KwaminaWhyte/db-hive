//! Searching a long dropdown.

/// Positions in `options` that match what was typed: labels that start with
/// the query first, then labels that contain it, each group in its original
/// order. Case is ignored. An empty query keeps everything.
///
/// Positions rather than labels, so two options with the same label stay
/// distinct and the caller gets back exactly the one that was picked.
pub fn matching<S: AsRef<str>>(options: &[S], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..options.len()).collect();
    }
    let mut starts = Vec::new();
    let mut contains = Vec::new();
    for (i, option) in options.iter().enumerate() {
        match option.as_ref().to_lowercase().find(&q) {
            Some(0) => starts.push(i),
            Some(_) => contains.push(i),
            None => {}
        }
    }
    starts.append(&mut contains);
    starts
}

#[cfg(test)]
mod tests {
    use super::matching;

    const ALL: [&str; 5] = ["postgres", "app_prod", "shop", "Production", "myapp"];

    #[test]
    fn an_empty_query_keeps_everything_in_order() {
        assert_eq!(matching(&ALL, "  "), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn prefix_matches_come_first_and_case_is_ignored() {
        assert_eq!(matching(&ALL, "PRO"), vec![3, 1]);
        assert_eq!(matching(&ALL, "app"), vec![1, 4]);
        assert!(matching(&ALL, "zzz").is_empty());
    }

    #[test]
    fn options_with_the_same_label_stay_distinct() {
        assert_eq!(matching(&["id", "name", "id"], "id"), vec![0, 2]);
    }
}
