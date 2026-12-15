//! GCS listing parser tests driven by the captures in tests/fixtures/gcs/.

use researcher::gcs::{decode_md5, parse_list, parse_object_name};
use std::path::Path;

/// The body of a capture: after its two `#` lines and the HTTP headers.
fn body(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/gcs")
        .join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let start = text.find("\r\n\r\n").expect("capture has headers") + 4;
    text[start..].to_string()
}

#[test]
fn first_page_has_a_token() {
    let p = parse_list(&body("list_cs-0701_page1.txt")).unwrap();
    assert_eq!(p.objects.len(), 3);
    assert_eq!(
        p.next_page_token.as_deref(),
        Some("Ch9hcnhpdi9jcy9wZGYvMDcwMS8wNzAxMDAzdjEucGRm")
    );
    let o = &p.objects[0];
    assert_eq!(o.name, "arxiv/cs/pdf/0701/0701001v1.pdf");
    assert_eq!(o.size, 182419);
    assert_eq!(o.generation, 1593689059712581);
    assert_eq!(o.md5, Some(decode_md5("HA8AFlNr2qNmIae70mGdOw==").unwrap()));
    assert_eq!(
        parse_object_name(&o.name),
        Some(("cs/0701001".to_string(), 1))
    );
}

#[test]
fn last_page_has_no_token() {
    let p = parse_list(&body("list_2311-18677_final.txt")).unwrap();
    assert_eq!(p.next_page_token, None);
    let versions: Vec<_> = p
        .objects
        .iter()
        .map(|o| parse_object_name(&o.name).unwrap())
        .collect();
    assert_eq!(
        versions,
        [("2311.18677".to_string(), 1), ("2311.18677".to_string(), 2)]
    );
}

#[test]
fn old_style_ids_of_other_archives() {
    let p = parse_list(&body("list_math-0002_2216.txt")).unwrap();
    assert_eq!(p.objects.len(), 5);
    assert_eq!(
        parse_object_name(&p.objects[4].name),
        Some(("math/0002216".to_string(), 5))
    );
}

#[test]
fn four_digit_new_style_ids() {
    let p = parse_list(&body("list_0704_page1.txt")).unwrap();
    assert!(p.next_page_token.is_some());
    assert_eq!(
        parse_object_name(&p.objects[0].name),
        Some(("0704.0001".to_string(), 1))
    );
}

#[test]
fn empty_folder_is_an_empty_object() {
    // A folder with nothing in it is `{}`: no items, no token.
    let b = body("list_2612_empty.txt");
    assert_eq!(b.trim(), "{}");
    let p = parse_list(&b).unwrap();
    assert!(p.objects.is_empty());
    assert_eq!(p.next_page_token, None);
}

#[test]
fn error_body_is_not_an_empty_listing() {
    let e = parse_list(&body("list_badtoken.txt")).unwrap_err();
    assert!(
        format!("{e:#}").contains("Next page token not valid"),
        "{e:#}"
    );
}
