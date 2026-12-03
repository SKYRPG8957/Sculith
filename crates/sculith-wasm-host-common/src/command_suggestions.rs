use sculith_core::command::{
    context::string_range::StringRange,
    suggestion::{
        Suggestion,
        suggestions::{Suggestions, SuggestionsBuilder},
    },
};
use sculith_util::text::TextComponent;

/// Applies the guest's UTF-8 replacement range within the command input.
#[must_use]
pub fn project_response(
    builder: &SuggestionsBuilder,
    start: u32,
    length: u32,
    values: impl IntoIterator<Item = (String, Option<TextComponent>)>,
) -> Suggestions {
    let span = response_span(&builder.input, start, length);
    // Consume the iterator even for an invalid span. The adapters take each owned tooltip
    // out of the guest's resource table as they iterate.
    let suggestions = values.into_iter().filter_map(|(value, tooltip)| {
        let (range, replaced) = span?;
        (value != replaced).then(|| Suggestion::new(range, value, tooltip))
    });
    Suggestions::create(
        &builder.input,
        builder.result.iter().cloned().chain(suggestions),
    )
}

fn response_span(input: &str, start: u32, length: u32) -> Option<(StringRange, &str)> {
    let end = usize::try_from(start.checked_add(length)?).ok()?;
    let start = usize::try_from(start).ok()?;
    let replaced = input.get(start..end)?;
    Some((StringRange::between(start, end), replaced))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const PREFIX: &str = "wasmworkerprobe ";
    const INPUT: &str = "wasmworkerprobe 가😀,win,tail";

    #[test]
    fn inner_utf8_span_preserves_the_surrounding_text_and_merges_with_other_ranges() {
        let builder = SuggestionsBuilder::new(INPUT, PREFIX.len());
        let tooltip = TextComponent::text("Opens a window");
        let suggestions = project_response(
            &builder,
            24,
            3,
            [
                ("window".into(), Some(tooltip.clone())),
                ("windmill".into(), None),
                ("windmill".into(), None),
                ("win".into(), None),
            ],
        );
        assert_eq!(suggestions.range, StringRange::between(24, 27));
        assert_eq!(suggestions.suggestions.len(), 2);
        let windmill = &suggestions.suggestions[0];
        let window = &suggestions.suggestions[1];
        assert_eq!(windmill.apply(INPUT), "wasmworkerprobe 가😀,windmill,tail");
        assert_eq!(window.apply(INPUT), "wasmworkerprobe 가😀,window,tail");
        assert_eq!(window.tooltip.as_ref(), Some(&tooltip));

        let sibling = SuggestionsBuilder::new(INPUT, 28).suggest("tails").build();
        let merged = Suggestions::merge(INPUT, [suggestions, sibling]);
        assert_eq!(merged.range, StringRange::between(24, INPUT.len()));
        assert_eq!(merged.suggestions.len(), 3);
        assert!(merged.suggestions.iter().any(|suggestion| {
            suggestion.apply(INPUT) == "wasmworkerprobe 가😀,window,tail"
                && suggestion.tooltip.as_ref() == Some(&tooltip)
        }));
        assert!(
            merged.suggestions.iter().any(|suggestion| {
                suggestion.apply(INPUT) == "wasmworkerprobe 가😀,win,tails"
            })
        );
    }

    #[test]
    fn inserts_at_an_empty_span_and_consumes_rejected_candidates() {
        let builder = SuggestionsBuilder::new(INPUT, PREFIX.len());
        let prepended = project_response(&builder, 0, 0, [("execute run ".into(), None)]);
        assert_eq!(prepended.range, StringRange::at(0));
        assert_eq!(
            prepended.suggestions[0].apply(INPUT),
            "execute run wasmworkerprobe 가😀,win,tail"
        );

        let inserted = project_response(&builder, 27, 0, [("dow".into(), None)]);
        assert_eq!(inserted.range, StringRange::at(27));
        assert_eq!(
            inserted.suggestions[0].apply(INPUT),
            "wasmworkerprobe 가😀,window,tail"
        );

        for (start, length) in [
            (16, 1),
            (17, 1),
            (20, 0),
            (24, 100),
            (u32::MAX, 0),
            (u32::MAX, 1),
        ] {
            let visited = Cell::new(0);
            let values = [
                ("window".into(), Some(TextComponent::text("Tooltip"))),
                ("windmill".into(), None),
            ]
            .into_iter()
            .inspect(|_| visited.set(visited.get() + 1));
            assert!(project_response(&builder, start, length, values).is_empty());
            assert_eq!(visited.get(), 2);
        }
    }
}
