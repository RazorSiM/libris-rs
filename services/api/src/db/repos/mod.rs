pub mod book_search;
pub mod books;
pub mod credentials;
pub mod jobs;
pub mod library_catalog;
pub mod opds;
pub mod reading;
pub mod settings;
pub mod stats;
pub mod users;

pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}
