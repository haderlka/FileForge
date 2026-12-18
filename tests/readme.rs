//! Release checks for README.md: the support button sits at the top, and its image
//! can't be stripped by sites that drop images whose URL mentions "buymeacoffee".

const COFFEE: &str = "https://buymeacoffee.com/haderlka";

fn readme() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).expect("README.md")
}

/// Image URLs from Markdown images `![alt](url)` and HTML `<img src="url">`.
fn image_urls(text: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("![") {
        rest = &rest[i + 2..];
        if let Some(j) = rest.find("](") {
            let after = &rest[j + 2..];
            if let Some(k) = after.find(')') {
                urls.push(&after[..k]);
            }
        }
    }
    let mut rest = text;
    while let Some(i) = rest.find("<img") {
        rest = &rest[i..];
        if let Some(j) = rest.find("src=\"") {
            let after = &rest[j + 5..];
            if let Some(k) = after.find('"') {
                urls.push(&after[..k]);
            }
        }
        rest = &rest[4..];
    }
    urls
}

#[test]
fn support_button_is_at_the_top() {
    let text = readme();
    let top = match text.find("\n## ") {
        Some(i) => &text[..i],
        None => &text,
    };
    let button = format!("/docs/support-button.png)]({COFFEE})");
    assert!(
        top.contains("[![") && top.contains(&button),
        "put the support button (docs/support-button.png linked to {COFFEE}) before the first ## heading"
    );
}

#[test]
fn readme_images_are_absolute_and_neutral() {
    for url in image_urls(&readme()) {
        assert!(url.starts_with("https://"), "README image {url} needs an absolute URL");
        assert!(
            !url.to_lowercase().contains("buymeacoffee"),
            "README image {url} mentions \"buymeacoffee\"; some sites strip such images"
        );
    }
}
