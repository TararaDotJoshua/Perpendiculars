//! Writes the file that tells macOS what an app is.

/// Whether a text can be in such a file as it is.
pub fn is_fine(text: &str) -> bool {
    !text
        .chars()
        .any(|letter| letter.is_control() || matches!(letter, '\u{fffe}' | '\u{ffff}'))
}

pub fn write(entries: &[(&str, &str)]) -> String {
    let mut file = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    for (key, value) in entries {
        let value: String = value.chars().filter(|c| is_fine(&c.to_string())).collect();
        let value = value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        file += &format!("\t<key>{key}</key>\n\t<string>{value}</string>\n");
    }
    // It has no windows, and is gone after a moment.
    file += "\t<key>LSUIElement</key>\n\t<true/>\n";
    file + "</dict>\n</plist>\n"
}
