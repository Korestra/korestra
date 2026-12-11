// SPDX-License-Identifier: Apache-2.0
//! What is read out of an attached file.
//! Every
//! fixture is built here with the format's own writer (zip, lopdf, image):
//! real files, not stand-ins for the parsers under test.

use std::io::Write;

use korestra_attachments::{prepare, zip_entry_text, Kind, Limits};

fn zip_of(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default().compression_method(method);
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }
    buf.into_inner()
}

fn stored(entries: &[(&str, &[u8])]) -> Vec<u8> {
    zip_of(entries, zip::CompressionMethod::Stored)
}

fn pdf_with(text: Option<&str>) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! {"Font" => dictionary! {"F1" => font_id}});
    let mut kids = vec![];
    for _ in 0..2 {
        let operations = match text {
            Some(t) => vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 24.into()]),
                Operation::new("Td", vec![100.into(), 600.into()]),
                Operation::new("Tj", vec![Object::string_literal(t)]),
                Operation::new("ET", vec![]),
            ],
            None => vec![],
        };
        let content = Content { operations };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
        });
        kids.push(page_id.into());
    }
    let pages = dictionary! {
        "Type" => "Pages", "Kids" => kids, "Count" => 2, "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages_id});
    doc.trailer.set("Root", catalog_id);
    let mut buf = Vec::new();
    doc.save_to(&mut buf).unwrap();
    buf
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

fn read(name: &str, bytes: &[u8]) -> korestra_attachments::Prepared {
    prepare(name, None, bytes, &Limits::default())
}

#[test]
fn text_and_code_are_read_as_text_and_the_name_is_made_safe() {
    let f = read(
        "../../etc/plan notes.md",
        "# Plan\nRoute bulk enquiries.".as_bytes(),
    );
    assert_eq!(f.kind, Kind::Text);
    assert_eq!(f.name, "plan notes.md");
    assert_eq!(f.media_type, "text/markdown");
    assert_eq!(f.text.as_deref(), Some("# Plan\nRoute bulk enquiries."));

    // An extension nobody listed is still text when it decodes as text.
    let code = read("main.zig", b"pub fn main() void {}\n");
    assert_eq!(code.kind, Kind::Text);
    assert!(code.text.unwrap().contains("pub fn main"));

    // UTF-16 with a byte-order mark.
    let mut utf16 = vec![0xFF, 0xFE];
    for u in "Dahej plant".encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(
        read("plants.txt", &utf16).text.as_deref(),
        Some("Dahej plant")
    );

    // HTML is read inert: no script.
    let html = read(
        "page.html",
        b"<html><body><p>Desk opens</p><script>alert(1)</script></body></html>",
    );
    let text = html.text.unwrap();
    assert!(
        text.contains("Desk opens") && !text.contains("alert"),
        "{text}"
    );

    // Bytes that are not text are binary.
    let bin = read("blob.dat", &[0u8, 1, 2, 3, 0, 0, 0, 9, 200, 201]);
    assert_eq!(bin.kind, Kind::Binary);
    assert!(bin.text.is_none());

    // Text longer than the bound is cut, and says so.
    let small = Limits {
        max_text_chars: 10,
        ..Limits::default()
    };
    let cut = prepare("long.txt", None, b"0123456789abcdef", &small);
    assert_eq!(cut.text.as_deref(), Some("0123456789"));
    assert!(cut.note.unwrap().contains("first 10"));
}

#[test]
fn a_pdf_gives_its_text_and_pages_and_a_scan_says_it_has_none() {
    let f = read("report.pdf", &pdf_with(Some("Capacity is 1200 tonnes")));
    assert_eq!(f.kind, Kind::Document);
    assert_eq!(f.media_type, "application/pdf");
    assert_eq!(f.meta["pages"], 2);
    let text = f.text.unwrap();
    assert!(text.contains("Capacity is 1200 tonnes"), "{text}");

    let scan = read("scan.pdf", &pdf_with(None));
    assert_eq!(scan.kind, Kind::Document);
    assert!(scan.text.is_none());
    assert!(scan.note.unwrap().contains("no text layer"));
    assert_eq!(scan.meta["scanned"], true);

    // Not a PDF after all: said, never a panic.
    let broken = read("broken.pdf", b"%PDF-1.5 this is not really a pdf");
    assert!(broken.text.is_none());
    assert!(broken.note.is_some());
}

#[test]
fn office_documents_give_their_text() {
    let docx = stored(&[(
        "word/document.xml",
        br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:r><w:t>Order desk plan</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Region</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Desk</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t xml:space="preserve">Line </w:t></w:r><w:r><w:tab/><w:t>two</w:t></w:r></w:p>
</w:body></w:document>"#,
    )]);
    let f = read("plan.docx", &docx);
    assert_eq!(f.kind, Kind::Document);
    assert_eq!(f.format, "docx");
    let text = f.text.unwrap();
    assert!(text.contains("Order desk plan\n"), "{text}");
    assert!(text.contains("Region | Desk"), "{text}");
    assert!(text.contains("Line \ttwo"), "{text}");

    let pptx = stored(&[
        (
            "ppt/slides/slide2.xml",
            br#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="p"><a:p><a:r><a:t>Second slide</a:t></a:r></a:p></p:sld>"#,
        ),
        (
            "ppt/slides/slide1.xml",
            br#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="p"><a:p><a:r><a:t>Launch in March</a:t></a:r></a:p></p:sld>"#,
        ),
        (
            "ppt/notesSlides/notesSlide1.xml",
            br#"<p:notes xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>Say the date twice</a:t></a:r></a:p></p:notes>"#,
        ),
    ]);
    let f = read("deck.pptx", &pptx);
    assert_eq!(f.format, "pptx");
    assert_eq!(f.meta["slides"], 2);
    let text = f.text.unwrap();
    let first = text.find("Launch in March").unwrap();
    let second = text.find("Second slide").unwrap();
    assert!(first < second, "slides in order: {text}");
    assert!(text.contains("Notes: Say the date twice"), "{text}");

    let xlsx = stored(&[
        ("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#),
        ("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
        ("xl/workbook.xml", br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Plants" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
        ("xl/_rels/workbook.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
        ("xl/worksheets/sheet1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Plant</t></is></c><c r="B1" t="inlineStr"><is><t>Capacity</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Dahej</t></is></c><c r="B2"><v>1200</v></c></row></sheetData></worksheet>"#),
    ]);
    let f = read("plants.xlsx", &xlsx);
    assert_eq!(f.format, "xlsx");
    let text = f.text.expect("sheet text");
    assert!(text.contains("## Sheet Plants"), "{text}");
    assert!(text.contains("Plant\tCapacity"), "{text}");
    assert!(text.contains("Dahej\t1200"), "{text}");

    let odt = stored(&[(
        "content.xml",
        br#"<office:document-content xmlns:office="o" xmlns:text="t"><office:body><office:text><text:h>Minutes</text:h><text:p>Desk opens<text:s/>in March</text:p></office:text></office:body></office:document-content>"#,
    )]);
    let f = read("minutes.odt", &odt);
    assert_eq!(f.format, "odt");
    let text = f.text.unwrap();
    assert!(text.contains("Minutes\nDesk opens in March"), "{text}");
}

#[test]
fn a_zip_lists_its_entries_and_reads_a_text_entry_but_never_a_bomb() {
    let z = zip_of(
        &[
            ("README.md", b"# Desk service" as &[u8]),
            ("src/main.rs", b"fn main() { route(); }"),
            ("assets/logo.bin", &[0u8, 0, 1, 2]),
            ("zeros.txt", &vec![b'0'; 3_000_000]),
        ],
        zip::CompressionMethod::Deflated,
    );
    let f = read("service.zip", &z);
    assert_eq!(f.kind, Kind::Archive);
    assert_eq!(f.meta["entries"].as_array().unwrap().len(), 4);
    let listing = f.text.unwrap();
    assert!(listing.contains("src/main.rs"), "{listing}");

    let limits = Limits::default();
    assert_eq!(
        zip_entry_text(&z, "src/main.rs", &limits).unwrap(),
        "fn main() { route(); }"
    );
    assert!(zip_entry_text(&z, "assets/logo.bin", &limits)
        .unwrap_err()
        .contains("not text"));
    assert!(zip_entry_text(&z, "nope.txt", &limits)
        .unwrap_err()
        .contains("no entry"));
    // 3 MB of zeros compress far past the ratio: refused, never inflated.
    let bomb = zip_entry_text(&z, "zeros.txt", &limits).unwrap_err();
    assert!(bomb.contains("compression ratio"), "{bomb}");
}

#[test]
fn images_are_made_fit_for_a_model() {
    // Small PNG: kept as it is.
    let small = read("chart.png", &png(40, 30));
    assert_eq!(small.kind, Kind::Image);
    assert_eq!(small.media_type, "image/png");
    assert_eq!(
        (small.meta["width"].clone(), small.meta["height"].clone()),
        (40.into(), 30.into())
    );
    assert!(small.model_bytes.is_none());

    // Too wide: scaled to 2 048 px, the original kept for download.
    let wide = read("panorama.png", &png(5_000, 100));
    let (bytes, media_type) = wide.model_bytes.clone().expect("scaled");
    let scaled = image::load_from_memory(&bytes).unwrap();
    assert_eq!(scaled.width(), 2_048);
    assert!(media_type.starts_with("image/"));
    assert!(wide.note.unwrap().contains("5000×100"));

    // A format models do not take is converted.
    let mut bmp = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .write_to(&mut bmp, image::ImageFormat::Bmp)
        .unwrap();
    let f = read("old.bmp", bmp.get_ref());
    assert_eq!(f.kind, Kind::Image);
    assert_eq!(f.model_bytes.unwrap().1, "image/png");

    // Says it is an image, is not: binary.
    let fake = read("photo.jpg", b"definitely not a jpeg");
    assert_ne!(fake.kind, Kind::Image);
}

#[test]
fn audio_and_video_are_recognised_by_their_bytes() {
    let mp3 = read(
        "standup.mp3",
        b"ID3\x04\x00\x00\x00\x00\x00\x00rest-of-audio",
    );
    assert_eq!(
        (mp3.kind, mp3.media_type.as_str()),
        (Kind::Audio, "audio/mpeg")
    );
    let mut mp4 = vec![0, 0, 0, 0x18];
    mp4.extend_from_slice(b"ftypisom\x00\x00\x02\x00isomiso2");
    let v = read("demo.mp4", &mp4);
    assert_eq!((v.kind, v.media_type.as_str()), (Kind::Video, "video/mp4"));
    let mut m4a = vec![0, 0, 0, 0x18];
    m4a.extend_from_slice(b"ftypM4A \x00\x00\x02\x00M4A isom");
    let a = read("call.m4a", &m4a);
    assert_eq!((a.kind, a.media_type.as_str()), (Kind::Audio, "audio/mp4"));
    let wav = read("note.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    assert_eq!(
        (wav.kind, wav.media_type.as_str()),
        (Kind::Audio, "audio/wav")
    );
    let webm = read("screen.webm", &[0x1A, 0x45, 0xDF, 0xA3, 1, 2, 3]);
    assert_eq!(webm.kind, Kind::Video);
    assert!(mp3.text.is_none() && v.text.is_none());
}
