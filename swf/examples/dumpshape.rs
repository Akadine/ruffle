use swf::*;
use std::fs::File;
use std::io::BufReader;

fn main() {
    let path = std::env::args().nth(1).unwrap();
    let file = File::open(path).unwrap();
    let reader = BufReader::new(file);
    let swf_buf = decompress_swf(reader).unwrap();
    let parsed = parse_swf(&swf_buf).unwrap();
    println!("version={} tags={}", parsed.header.version(), parsed.tags.len());

    for tag in parsed.tags {
        match tag {
            Tag::DefineShape(shape_box) => show_shape(*shape_box),
            Tag::DefineButton(button) => show_button(*button),
            Tag::DefineButton2(button) => show_button(*button),
            _ => {}
        }
    }
}

fn show_button(button: Button<'_>) {
    println!("button id={} trackAsMenu={}", button.id, button.is_track_as_menu);
    for (i, rec) in button.records.iter().enumerate() {
        println!(
            "  rec{} flags={:?} char={} depth={} matrix=({:?},{:?},{:?},{:?},{:.2},{:.2}) add=({},{},{},{}) mul=({:?},{:?},{:?},{:?})",
            i,
            rec.states,
            rec.id,
            rec.depth,
            rec.matrix.a,
            rec.matrix.b,
            rec.matrix.c,
            rec.matrix.d,
            rec.matrix.tx.to_pixels(),
            rec.matrix.ty.to_pixels(),
            rec.color_transform.r_add,
            rec.color_transform.g_add,
            rec.color_transform.b_add,
            rec.color_transform.a_add,
            rec.color_transform.r_multiply,
            rec.color_transform.g_multiply,
            rec.color_transform.b_multiply,
            rec.color_transform.a_multiply,
        );
    }
}

fn show_shape(shape: Shape) {
    let b = shape.shape_bounds;
    println!("shape id={} shape_version={}", shape.id, shape.version);
    println!(
        "  bounds_px=({:.2},{:.2})..({:.2},{:.2})",
        b.x_min.to_pixels(),
        b.y_min.to_pixels(),
        b.x_max.to_pixels(),
        b.y_max.to_pixels()
    );
    for (i, style) in shape.styles.fill_styles.iter().enumerate() {
        match style {
            FillStyle::Color(c) =>
                println!("  fill[{}] SOLID rgb=({},{},{}) a={}", i, c.r, c.g, c.b, c.a),
            FillStyle::LinearGradient(g) =>
                show_gradient(i, "LINEAR", g),
            FillStyle::RadialGradient(g) =>
                show_gradient(i, "RADIAL", g),
            FillStyle::FocalGradient { gradient, .. } =>
                show_gradient(i, "FOCAL", gradient),
            FillStyle::Bitmap { .. } =>
                println!("  fill[{}] BITMAP", i),
        }
    }
    println!("  line_styles={}", shape.styles.line_styles.len());
    println!("  records={}", shape.shape.len());
}

fn show_gradient(i: usize, kind: &str, g: &Gradient) {
    let m = g.matrix;
    println!(
        "  fill[{}] {} matrix=({:.5},{:.5},{:.5},{:.5},{:.2},{:.2}) spread={} stops={}",
        i,
        kind,
        m.a,
        m.b,
        m.c,
        m.d,
        m.tx.to_pixels(),
        m.ty.to_pixels(),
        match g.spread {
            GradientSpread::Pad => "pad",
            GradientSpread::Reflect => "reflect",
            GradientSpread::Repeat => "repeat",
        },
        g.records.len()
    );
    for s in &g.records {
        println!("    stop ratio={} rgb=({},{},{},{})", s.ratio, s.color.r, s.color.g, s.color.b, s.color.a);
    }
}
