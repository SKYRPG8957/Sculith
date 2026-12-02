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
        ArgumentType::<CommandSource>::parse(&StringArgumentType::SingleWord, reader)
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &CommandSource,
    ) -> Result<Self::Item, CommandSyntaxError> {
        if let CommandSender::Player(player) = &source.output
            && player.as_java().is_some()
        {
            self.parse(reader)
        } else {
            read_bedrock_tag_name(reader)
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        ArgumentType::<CommandSource>::client_side_parser(&StringArgumentType::SingleWord)
    }

    fn examples(&self) -> Vec<String> {
        ArgumentType::<CommandSource>::examples(&StringArgumentType::SingleWord)
    }
}

fn read_bedrock_tag_name(reader: &mut StringReader) -> Result<String, CommandSyntaxError> {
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
    while reader.peek().is_some_and(|character| {
        StringReader::is_allowed_in_unquoted_string(character)
            || character == ':'
            || (!character.is_ascii() && !character.is_whitespace() && !character.is_control())
    }) {
        reader.skip();
    }
    Ok(reader.read_part()[start..].to_owned())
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
    fn tag_names_keep_the_ordinary_java_word_parser() {
        let mut reader = StringReader::new("foo:bar");
        assert!(
            TagNameArgumentType
                .parse(&mut reader)
                .is_ok_and(|value| value == "foo")
        );
        assert_eq!(reader.remaining_part(), ":bar");
    }

    #[test]
    fn shared_command_sources_accept_quoted_tag_names() {
        let mut reader = StringReader::new(r#""name with spaces""#);
        assert!(
            TagNameArgumentType
                .parse_with_source(&mut reader, &CommandSource::dummy())
                .is_ok_and(|value| value == "name with spaces")
        );
    }
}
