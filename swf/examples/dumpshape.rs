use std::fs::File;
use std::io::BufReader;
use swf::*;

fn main() {
    let path = std::env::args().nth(1).unwrap();
    let file = File::open(path).unwrap();
    let reader = BufReader::new(file);
    let swf_buf = decompress_swf(reader).unwrap();
    let parsed = parse_swf(&swf_buf).unwrap();
    println!(
        "version={} tags={}",
        parsed.header.version(),
        parsed.tags.len()
    );

    for tag in parsed.tags {
        match tag {
            Tag::DefineShape(shape_box) => show_shape(*shape_box),
            Tag::DefineMorphShape(morph_box) => show_morph(*morph_box),
            Tag::DefineSprite(sprite) => {
                println!("sprite id={} frames={}", sprite.id, sprite.num_frames);
                for t in sprite.tags {
                    if let Tag::PlaceObject(po) = t {
                        println!("  place {:?}", po);
                    }
                }
            }
            Tag::PlaceObject(po) => println!("root place {:?}", po),
            Tag::DefineButton(button) => show_button(*button),
            Tag::DefineButton2(button) => show_button(*button),
            _ => {}
        }
    }
}

fn show_morph(morph: DefineMorphShape) {
    println!(
        "morph id={} version={} flags={:08b}",
        morph.id,
        morph.version,
        morph.flags.bits()
    );
    for (name, side) in [("start", morph.start), ("end", morph.end)] {
        println!(
            "  {} shape_bounds={:?} edge_bounds={:?} fills={} line_styles={}",
            name,
            side.shape_bounds,
            side.edge_bounds,
            side.fill_styles.len(),
            side.line_styles.len()
        );
        for (i, st) in side.line_styles.iter().enumerate() {
            println!("    line {} {:?}", i, st);
        }
        for (i, style) in side.fill_styles.iter().enumerate() {
            match style {
                FillStyle::Color(c) => println!(
                    "    fill {} SOLID rgb=({},{},{}) a={}",
                    i, c.r, c.g, c.b, c.a
                ),
                FillStyle::LinearGradient(g) => show_gradient(i, "LINEAR", g),
                FillStyle::RadialGradient(g) => show_gradient(i, "RADIAL", g),
                FillStyle::FocalGradient { gradient, .. } => show_gradient(i, "FOCAL", gradient),
                FillStyle::Bitmap { .. } => println!("    fill {} BITMAP", i),
            }
        }
        let newStyles = side
            .shape
            .iter()
            .filter(|r| matches!(r, ShapeRecord::StyleChange(_)))
            .count();
        println!("    records={} newStyles={}", side.shape.len(), newStyles);
        for (ri, rec) in side.shape.iter().enumerate() {
            match rec {
                ShapeRecord::StyleChange(sd) => {
                    println!(
                        "    rec={} StyleChange move_to={:?} fill0={:?} fill1={:?} line={:?} new_styles={}",
                        ri,
                        sd.move_to,
                        sd.fill_style_0,
                        sd.fill_style_1,
                        sd.line_style,
                        sd.new_styles.is_some()
                    );
                    if let Some(styles) = &sd.new_styles {
                        println!(
                            "      new fill_styles={} line_styles={}",
                            styles.fill_styles.len(),
                            styles.line_styles.len()
                        );
                        for (si, st) in styles.fill_styles.iter().enumerate() {
                            match st {
                                FillStyle::Color(c) => println!(
                                    "        new fill {} SOLID rgb=({},{},{}) a={}",
                                    si, c.r, c.g, c.b, c.a
                                ),
                                FillStyle::LinearGradient(g) => show_gradient(si, "LINEAR", g),
                                FillStyle::RadialGradient(g) => show_gradient(si, "RADIAL", g),
                                FillStyle::FocalGradient { gradient, .. } => {
                                    show_gradient(si, "FOCAL", gradient)
                                }
                                FillStyle::Bitmap { .. } => {
                                    println!("        new fill {} BITMAP", si)
                                }
                            }
                        }
                    }
                }
                ShapeRecord::StraightEdge { delta } => println!(
                    "    rec={} straight dx={} dy={}",
                    ri,
                    delta.dx.get(),
                    delta.dy.get()
                ),
                ShapeRecord::CurvedEdge {
                    control_delta,
                    anchor_delta,
                } => println!(
                    "    rec={} curved cdx={} cdy={} adx={} ady={}",
                    ri,
                    control_delta.dx.get(),
                    control_delta.dy.get(),
                    anchor_delta.dx.get(),
                    anchor_delta.dy.get()
                ),
            }
        }
    }
}

fn show_button(button: Button<'_>) {
    println!(
        "button id={} trackAsMenu={}",
        button.id, button.is_track_as_menu
    );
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
            FillStyle::Color(c) => println!(
                "  fill[{}] SOLID rgb=({},{},{}) a={}",
                i, c.r, c.g, c.b, c.a
            ),
            FillStyle::LinearGradient(g) => show_gradient(i, "LINEAR", g),
            FillStyle::RadialGradient(g) => show_gradient(i, "RADIAL", g),
            FillStyle::FocalGradient { gradient, .. } => show_gradient(i, "FOCAL", gradient),
            FillStyle::Bitmap { .. } => println!("  fill[{}] BITMAP", i),
        }
    }
    for (i, style) in shape.styles.line_styles.iter().enumerate() {
        println!("  line[{}] {:?}", i, style);
    }
    println!("  line_styles={}", shape.styles.line_styles.len());
    println!("  records={}", shape.shape.len());
    for (ri, rec) in shape.shape.iter().enumerate() {
        match rec {
            ShapeRecord::StyleChange(sd) => println!(
                "    rec={} StyleChange move_to={:?} fill0={:?} fill1={:?} line={:?} new_styles={}",
                ri,
                sd.move_to,
                sd.fill_style_0,
                sd.fill_style_1,
                sd.line_style,
                sd.new_styles.is_some()
            ),
            ShapeRecord::StraightEdge { .. } => println!("    rec={} straight", ri),
            ShapeRecord::CurvedEdge { .. } => println!("    rec={} curved", ri),
        }
    }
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
        println!(
            "    stop ratio={} rgb=({},{},{},{})",
            s.ratio, s.color.r, s.color.g, s.color.b, s.color.a
        );
    }
}
