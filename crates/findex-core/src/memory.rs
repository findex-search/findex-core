//! A naive linear-scan [`SearchBackend`] for spikes and tests. It is **not** the Search Engine:
//! it understands only space-separated substrings (all must match) or one regex.

use findex_proto::v1::{
    MatchOptions, QueryRequest, QueryResponse, Result as QueryResult, SortField,
};
use regex::RegexBuilder;

use crate::{SearchBackend, SearchError};

/// Holds Results in a `Vec` and scans them for every Query.
#[derive(Debug, Default)]
pub struct MemorySearch {
    results: Vec<QueryResult>,
}

impl MemorySearch {
    /// Creates a backend over the given Results.
    #[must_use]
    pub fn new(results: Vec<QueryResult>) -> Self {
        Self { results }
    }
}

enum Matcher {
    Terms {
        terms: Vec<String>,
        match_case: bool,
    },
    Regex(regex::Regex),
}

impl Matcher {
    fn compile(query: &str, options: MatchOptions) -> Result<Self, SearchError> {
        if options.regex {
            let re = RegexBuilder::new(query)
                .case_insensitive(!options.match_case)
                .build()
                .map_err(|e| SearchError::InvalidQuery(e.to_string()))?;
            return Ok(Self::Regex(re));
        }
        let fold = |s: &str| {
            if options.match_case {
                s.to_owned()
            } else {
                s.to_lowercase()
            }
        };
        Ok(Self::Terms {
            terms: query.split_whitespace().map(fold).collect(),
            match_case: options.match_case,
        })
    }

    fn is_match(&self, haystack: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(haystack),
            Self::Terms { terms, match_case } => {
                let folded;
                let text = if *match_case {
                    haystack
                } else {
                    folded = haystack.to_lowercase();
                    &folded
                };
                terms.iter().all(|t| text.contains(t.as_str()))
            }
        }
    }
}

/// This spike backend can't honour these options; refusing is better than wrong Results.
fn reject_unsupported(o: MatchOptions) -> Result<(), SearchError> {
    let unsupported = [
        (o.match_whole_word, "whole_word"),
        (o.match_prefix, "prefix"),
        (o.match_suffix, "suffix"),
        (o.ignore_punctuation, "ignore_punctuation"),
        (o.ignore_whitespace, "ignore_whitespace"),
    ];
    match unsupported.iter().find(|(on, _)| *on) {
        Some((_, name)) => Err(SearchError::InvalidQuery(format!(
            "option {name} is not supported yet"
        ))),
        None => Ok(()),
    }
}

fn haystack(result: &QueryResult, match_path: bool) -> String {
    if match_path {
        format!("{}/{}", result.display_parent_path, result.display_name)
    } else {
        result.display_name.clone()
    }
}

fn sort_key_cmp(field: SortField, a: &QueryResult, b: &QueryResult) -> std::cmp::Ordering {
    let size = |e: &QueryResult| e.attributes.as_ref().and_then(|x| x.size);
    let modified = |e: &QueryResult| e.attributes.as_ref().and_then(|x| x.date_modified_ns);
    let created = |e: &QueryResult| e.attributes.as_ref().and_then(|x| x.date_created_ns);
    let attrs = |e: &QueryResult| e.attributes.as_ref().and_then(|x| x.windows_attributes);
    let (an, bn) = (&a.display_name, &b.display_name);
    match field {
        SortField::Path => a
            .display_parent_path
            .cmp(&b.display_parent_path)
            .then_with(|| an.cmp(bn)),
        SortField::Attributes => attrs(a).cmp(&attrs(b)),
        SortField::Device => a.device_name.cmp(&b.device_name),
        SortField::Size => size(a).cmp(&size(b)),
        SortField::DateModified => modified(a).cmp(&modified(b)),
        SortField::DateCreated => created(a).cmp(&created(b)),
        SortField::Extension => extension(an).cmp(&extension(bn)),
        SortField::Name | SortField::Unspecified => an.to_lowercase().cmp(&bn.to_lowercase()),
    }
}

/// Extension per the glossary: lowercased text after the last `.`; empty for `.bashrc` or `name.`.
fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_lowercase(),
        _ => String::new(),
    }
}

impl SearchBackend for MemorySearch {
    fn query(&self, request: &QueryRequest) -> Result<QueryResponse, SearchError> {
        let options = request.options.unwrap_or_default();
        let filter_options = request.filter_options.unwrap_or_default();
        reject_unsupported(options)?;
        reject_unsupported(filter_options)?;
        let matcher = Matcher::compile(&request.query, options)?;
        let filter = Matcher::compile(&request.filter, filter_options)?;
        let mut hits: Vec<&QueryResult> = self
            .results
            .iter()
            .filter(|r| {
                matcher.is_match(&haystack(r, options.match_path))
                    && filter.is_match(&haystack(r, filter_options.match_path))
            })
            .collect();

        let field = request.sort();
        hits.sort_by(|a, b| sort_key_cmp(field, a, b));
        if request.descending {
            hits.reverse();
        }

        let total = hits.len() as u64;
        let offset = usize::try_from(request.offset).unwrap_or(usize::MAX);
        let count = if request.count == 0 {
            usize::MAX
        } else {
            request.count as usize
        };
        Ok(QueryResponse {
            total_results: total,
            results: hits.into_iter().skip(offset).take(count).cloned().collect(),
            ..QueryResponse::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use findex_proto::v1::{Attributes, EntryKind};

    fn file(path: &str, name: &str, size: u64) -> QueryResult {
        QueryResult {
            device_id: "dev".into(),
            display_parent_path: path.into(),
            display_name: name.into(),
            kind: EntryKind::File.into(),
            attributes: Some(Attributes {
                size: Some(size),
                ..Attributes::default()
            }),
            ..QueryResult::default()
        }
    }

    fn names(resp: &QueryResponse) -> Vec<&str> {
        resp.results
            .iter()
            .map(|r| r.display_name.as_str())
            .collect()
    }

    fn backend() -> MemorySearch {
        MemorySearch::new(vec![
            file("/a", "Holiday.JPG", 30),
            file("/b", "notes.txt", 10),
            file("/holiday", "x.txt", 20),
        ])
    }

    #[test]
    fn extension_follows_glossary() {
        assert_eq!(extension("a.TXT"), "txt");
        assert_eq!(extension(".bashrc"), "");
        assert_eq!(extension("noext"), "");
        assert_eq!(extension("a.tar.gz"), "gz");
    }

    #[test]
    fn terms_match_name_case_insensitively() -> Result<(), SearchError> {
        let resp = backend().query(&QueryRequest {
            query: "holiday".into(),
            ..QueryRequest::default()
        })?;
        assert_eq!(names(&resp), ["Holiday.JPG"]);
        Ok(())
    }

    #[test]
    fn match_path_and_sort_by_size_descending() -> Result<(), SearchError> {
        let request = QueryRequest {
            query: "holiday".into(),
            options: Some(MatchOptions {
                match_path: true,
                ..MatchOptions::default()
            }),
            sort: SortField::Size.into(),
            descending: true,
            ..QueryRequest::default()
        };
        let resp = backend().query(&request)?;
        assert_eq!(names(&resp), ["Holiday.JPG", "x.txt"]);
        Ok(())
    }

    #[test]
    fn offset_and_count_page_but_total_counts_all() -> Result<(), SearchError> {
        let request = QueryRequest {
            query: "t".into(),
            offset: 1,
            count: 1,
            ..QueryRequest::default()
        };
        let resp = backend().query(&request)?;
        assert_eq!(resp.total_results, 2);
        assert_eq!(names(&resp), ["x.txt"]);
        Ok(())
    }

    #[test]
    fn filter_narrows_results() -> Result<(), SearchError> {
        let request = QueryRequest {
            query: "t".into(),
            filter: "notes".into(),
            ..QueryRequest::default()
        };
        assert_eq!(names(&backend().query(&request)?), ["notes.txt"]);
        Ok(())
    }

    #[test]
    fn unsupported_option_is_rejected() {
        let request = QueryRequest {
            options: Some(MatchOptions {
                match_prefix: true,
                ..MatchOptions::default()
            }),
            ..QueryRequest::default()
        };
        assert!(matches!(
            backend().query(&request),
            Err(SearchError::InvalidQuery(_))
        ));
    }

    #[test]
    fn bad_regex_is_invalid_query() {
        let request = QueryRequest {
            query: "(".into(),
            options: Some(MatchOptions {
                regex: true,
                ..MatchOptions::default()
            }),
            ..QueryRequest::default()
        };
        assert!(matches!(
            backend().query(&request),
            Err(SearchError::InvalidQuery(_))
        ));
    }
}
