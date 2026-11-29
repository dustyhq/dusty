use std::path::Path;

use dusty_media::{MediaKind, detect};

#[test]
fn signatures_override_extensions() {
    use MediaKind::{Audio, Image, Vector, Video};

    let mut vorbis = b"OggS\0".to_vec();
    vorbis.resize(26, 0);
    vorbis.extend(b"\x01\x07\x01vorbis");
    let mut opus = vorbis[..26].to_vec();
    opus.extend(b"\x01\x08OpusHead");
    let mut transport = [0; 377];
    for offset in [0, 188, 376] {
        transport[offset] = 0x47;
    }

    let cases: &[(&[u8], MediaKind)] = &[
        (b"\x89PNG\r\n\x1a\n", Image),
        (b"\xff\xd8\xff", Image),
        (b"GIF87a", Image),
        (b"GIF89a", Image),
        (b"RIFF\x16\0\0\0WEBP", Image),
        (b"BM\x1a\0\0\0\0\0\0\0", Image),
        (b"\0\0\x01\0", Image),
        (b"II*\0", Image),
        (b"MM\0*", Image),
        (b"qoif\0\0\0\x01\0\0\0\x01\x04\0", Image),
        (b"P6\n# example\n2 2\n255\n", Image),
        (b"\xef\xbb\xbf <svg/>", Vector),
        (b"<?xml version='1.0'?>\n<!-- hi -->\n<svg />", Vector),
        (b"\0\0\0\x10ftypisom\0\0\0\0", Video),
        (b"\0\0\0\x10ftypqt  \0\0\0\0", Video),
        (b"\x1a\x45\xdf\xa3", Video),
        (b"RIFF\x16\0\0\0AVI ", Video),
        (&transport, Video),
        (b"FLV\x01\x05", Video),
        (b"ID3\x04\0\0\0\0\0\0", Audio),
        (b"\xff\xfb\x90\x64", Audio),
        (b"fLaC", Audio),
        (b"RIFF\x16\0\0\0WAVE", Audio),
        (&vorbis, Audio),
        (&opus, Audio),
        (b"\0\0\0\x10ftypM4A \0\0\0\0", Audio),
        (b"\0\0\0\x14ftypisom\0\0\0\0M4A ", Audio),
        (b"FORM\0\0\0\x16AIFF", Audio),
        (b"FORM\0\0\0\x16AIFC", Audio),
    ];
    for &(head, kind) in cases {
        assert_eq!(
            detect(Path::new("misleading.txt"), head),
            Some(kind),
            "{head:?}"
        );
    }
}

#[test]
fn a_media_name_or_signature_word_does_not_make_text_media() {
    for name in [
        "song.mp3",
        "pic.PNG",
        "sketch.svg",
        "texture.tga",
        "clip.mov",
    ] {
        for head in [
            &b"a readme"[..],
            b"some text about <svg/>",
            b"ID3 tag notes for the album",
            b"BMP is a format",
            b"P3 is sometimes used in ppm",
            b"<?xml version='1.0'?><!-- <svg/> --><page/>",
            b"<svg-test/>",
            b"RIFF and WAVE",
            b"FLV metadata",
        ] {
            assert_eq!(detect(Path::new(name), head), None, "{name}: {head:?}");
        }
    }
}
