use sculith_nbt::{Error, Nbt, NbtCompound};
use std::io::{Cursor, ErrorKind, Read};

fn document() -> Nbt {
    let mut root = NbtCompound::new();
    let mut station = NbtCompound::new();
    station.put_string("name", "Café Central".to_owned());
    station.put_int("platform", 4);
    root.put_compound("station", station);
    Nbt::new("map".to_owned(), root)
}

fn is_eof(result: Result<Nbt, Error>) -> bool {
    matches!(result, Err(Error::Incomplete(e)) if e.kind() == ErrorKind::UnexpectedEof)
}

#[test]
fn complete_stream_field_preserves_the_following_field() -> Result<(), Error> {
    let expected = document();
    let payload = expected.clone().write_bedrock_ordered()?;
    let mut packet_fields = payload.to_vec();
    packet_fields.extend_from_slice(b"next field");
    let mut reader = Cursor::new(packet_fields);
    assert_eq!(Nbt::read_bedrock(&mut reader)?, expected);
    let mut remaining = Vec::new();
    reader
        .read_to_end(&mut remaining)
        .map_err(Error::Incomplete)?;
    assert_eq!(remaining, b"next field");
    Ok(())
}

#[test]
fn incomplete_stream_document_is_not_reported_as_complete() -> Result<(), Error> {
    let payload = document().write_bedrock_ordered()?;
    for len in 0..payload.len() {
        assert!(is_eof(Nbt::read_bedrock(&mut Cursor::new(&payload[..len]))));
    }
    Ok(())
}

#[test]
fn complete_slice_field_can_be_followed_by_another_document() -> Result<(), Error> {
    let first = document();
    let second = Nbt::default();
    let mut packet_fields = first.clone().write_bedrock_ordered()?.to_vec();
    packet_fields.extend_from_slice(&second.clone().write_bedrock_ordered()?);
    packet_fields.extend_from_slice(b"next field");
    let mut remaining = packet_fields.as_slice();
    assert_eq!(Nbt::read_bedrock_slice(&mut remaining)?, first);
    assert_eq!(Nbt::read_bedrock_slice(&mut remaining)?, second);
    assert_eq!(remaining, b"next field");
    Ok(())
}

#[test]
fn truncated_slice_does_not_consume_any_of_the_packet_fields() -> Result<(), Error> {
    let payload = document().write_bedrock_ordered()?;
    for len in 0..payload.len() {
        let stub = &payload[..len];
        let mut remaining = stub;
        assert!(is_eof(Nbt::read_bedrock_slice(&mut remaining)));
        assert_eq!(remaining, stub);
    }
    Ok(())
}

#[test]
fn stream_reads_a_complete_string_across_buffer_boundaries() -> Result<(), Error> {
    let mut expected = document();
    expected.root_tag.put_string("label", "Café".repeat(2_000));
    let payload = expected.clone().write_bedrock_ordered()?;
    let mut source = std::io::BufReader::with_capacity(17, payload.as_ref());
    assert_eq!(Nbt::read_bedrock(&mut source)?, expected);
    Ok(())
}
