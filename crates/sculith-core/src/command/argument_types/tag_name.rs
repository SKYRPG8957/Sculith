use crate::command::{
    CommandSender, CommandSource,
    argument_types::{
        argument_type::{ArgumentType, JavaClientArgumentType},
        core::string::StringArgumentType,
    },
    errors::command_syntax_error::CommandSyntaxError,
    errors::error_types::READER_EXPECTED_END_QUOTE,
    string_reader::StringReader,
};

/// A free-form tag name with a dedicated Bedrock completion catalog.
pub struct TagNameArgumentType;

impl ArgumentType<CommandSource> for TagNameArgumentType {
    type Item = String;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        ArgumentType::<CommandSource>::parse(&StringArgumentType::QuotablePhrase, reader)
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &CommandSource,
    ) -> Result<Self::Item, CommandSyntaxError> {
        let shared_single_quote =
            reader.peek() == Some('\'') && !matches!(&source.output, CommandSender::Player(_));
        if uses_bedrock_tag_syntax(source) && !shared_single_quote {
            read_bedrock_tag_name(reader)
        } else {
            self.parse(reader)
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        ArgumentType::<CommandSource>::client_side_parser(&StringArgumentType::QuotablePhrase)
    }

    fn examples(&self) -> Vec<String> {
        ArgumentType::<CommandSource>::examples(&StringArgumentType::QuotablePhrase)
    }
}

/// Returns whether the source uses Bedrock-style tag syntax by default.
#[must_use]
pub fn uses_bedrock_tag_syntax(source: &CommandSource) -> bool {
    !matches!(&source.output, CommandSender::Player(player) if player.as_java().is_some())
}

/// Tests whether a character can appear in an unquoted Bedrock tag.
#[must_use]
pub const fn is_bedrock_tag_word_character(character: char) -> bool {
    StringReader::is_allowed_in_unquoted_string(character)
        || character == ':'
        || (!character.is_ascii() && !character.is_whitespace() && !character.is_control())
}

/// Reads a tag name using Bedrock's word and double-quote syntax.
pub fn read_bedrock_tag_name(reader: &mut StringReader) -> Result<String, CommandSyntaxError> {
    if reader.peek() == Some('"') {
        reader.skip();
        let mut name = String::new();
        while let Some(character) = reader.read() {
            match character {
                '"' => return Ok(name),
                '\\' => {
                    let Some(escaped) = reader.read() else { break };
                    // Bedrock consumes the backslash before any quoted character.
                    name.push(escaped);
                }
                _ => name.push(character),
            }
        }
        return Err(READER_EXPECTED_END_QUOTE.create(reader));
    }

    let start = reader.cursor();
    while reader.peek().is_some_and(is_bedrock_tag_word_character) {
        reader.skip();
    }
    Ok(reader.read_part()[start..].to_owned())
}

/// Quotes a command string with the specified single or double quote.
#[must_use]
pub fn quote_command_string(value: &str, quote: char) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push(quote);
    for character in value.chars() {
        if character == quote || character == '\\' {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push(quote);
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bedrock_tag_names_accept_native_word_and_quote_forms() {
        for (input, name, remaining) in [
            ("foo:bar", "foo:bar", ""),
            ("한글태그", "한글태그", ""),
            ("광맥✨", "광맥✨", ""),
            (r#""name with spaces""#, "name with spaces", ""),
            (r#""foo%bar""#, "foo%bar", ""),
            (r#""foo\" \\bar""#, r#"foo" \bar"#, ""),
            (r#""part\nnext""#, "partnnext", ""),
            (r#""""#, "", ""),
            ("foo%bar", "foo", "%bar"),
            ("key=value", "key", "=value"),
            ("two words", "two", " words"),
            ("'single'", "", "'single'"),
        ] {
            let mut reader = StringReader::new(input);
            assert!(
                read_bedrock_tag_name(&mut reader).is_ok_and(|value| value == name),
                "{input:?}"
            );
            assert_eq!(reader.remaining_part(), remaining, "{input:?}");
        }
    }

    #[test]
    fn java_tag_names_accept_words_and_quoted_phrases() {
        for (input, name, remaining) in [
            ("PlainWord-1", "PlainWord-1", ""),
            ("foo:bar", "foo", ":bar"),
            (r#""foo:bar 한글😀""#, "foo:bar 한글😀", ""),
            (r#""foo\" \\bar""#, r#"foo" \bar"#, ""),
            (r"'has\' apostrophe'", "has' apostrophe", ""),
            (r#""""#, "", ""),
        ] {
            let mut reader = StringReader::new(input);
            assert!(
                TagNameArgumentType
                    .parse(&mut reader)
                    .is_ok_and(|value| value == name),
                "{input:?}"
            );
            assert_eq!(reader.remaining_part(), remaining, "{input:?}");
        }
    }

    #[test]
    fn shared_command_sources_accept_quoted_tag_names() {
        for input in [r#""name with spaces""#, "'name with spaces'"] {
            let mut reader = StringReader::new(input);
            assert!(
                TagNameArgumentType
                    .parse_with_source(&mut reader, &CommandSource::dummy())
                    .is_ok_and(|value| value == "name with spaces")
            );
        }
    }
}
