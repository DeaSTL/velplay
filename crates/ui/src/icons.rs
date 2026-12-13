//! Vector icon definitions for `velplayui`, rasterized on demand via
//! `vellum::icon::IconBuilder` into `vellum::text::TextEngine`'s R8 glyph atlas
//! so icons draw in the same single `vkCmdDraw` pass as text.

use std::f32::consts::PI;
use vellum::icon::IconBuilder;
#[cfg(test)]
use vellum::icon::rasterize_prims;
use vellum::prim::DrawList;
use vellum::text::TextEngine;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Icon {
    BrandMark = 1,
    Play = 2,
    Pause = 3,
    Next = 4,
    Prev = 5,
    Volume = 6,
    Mute = 7,
    Search = 8,
    Shuffle = 9,
    Repeat = 10,
    RepeatOne = 11,
    Mix = 12,
    Remove = 13,
    Note = 14,
    Plus = 15,
    Home = 16,
    Artist = 17,
    Album = 18,
    Star = 19,
    Starred = 20,
    Radio = 21,
    Playlist = 22,
    Back = 23,
    Forward = 24,
    More = 25,
    Grip = 26,
    Queue = 27,
    PlayNext = 28,
    Expand = 29,
    Grid = 30,
    List = 31,
    Theme = 32,
    Eye = 33,
    EyeOff = 34,
    Check = 35,
}

#[cfg(test)]
pub const ALL_ICONS: &[Icon] = &[
    Icon::BrandMark,
    Icon::Play,
    Icon::Pause,
    Icon::Next,
    Icon::Prev,
    Icon::Volume,
    Icon::Mute,
    Icon::Search,
    Icon::Shuffle,
    Icon::Repeat,
    Icon::RepeatOne,
    Icon::Mix,
    Icon::Remove,
    Icon::Note,
    Icon::Plus,
    Icon::Home,
    Icon::Artist,
    Icon::Album,
    Icon::Star,
    Icon::Starred,
    Icon::Radio,
    Icon::Playlist,
    Icon::Back,
    Icon::Forward,
    Icon::More,
    Icon::Grip,
    Icon::Queue,
    Icon::PlayNext,
    Icon::Expand,
    Icon::Grid,
    Icon::List,
    Icon::Theme,
    Icon::Eye,
    Icon::EyeOff,
    Icon::Check,
];

const PLAY_TRI: &[(f32, f32)] = &[(8.75, 5.75), (8.75, 18.25), (18.75, 12.0)];
const NEXT_TRI: &[(f32, f32)] = &[(5.7, 6.3), (5.7, 17.7), (13.7, 12.0)];
const PREV_TRI: &[(f32, f32)] = &[(18.3, 6.3), (18.3, 17.7), (10.3, 12.0)];
const SPEAKER_CONE: &[(f32, f32)] = &[
    (4.0, 9.5),
    (7.2, 9.5),
    (12.0, 5.5),
    (12.0, 18.5),
    (7.2, 14.5),
    (4.0, 14.5),
];
const STAR_PTS: &[(f32, f32)] = &[
    (12.0, 3.8),
    (14.5, 8.9),
    (20.1, 9.7),
    (16.1, 13.7),
    (17.0, 19.3),
    (12.0, 16.6),
    (7.0, 19.3),
    (7.9, 13.7),
    (3.9, 9.7),
    (9.5, 8.9),
];
const QUEUE_TRI: &[(f32, f32)] = &[(15.0, 13.5), (15.0, 19.5), (20.0, 16.5)];
const PLAY_NEXT_TRI: &[(f32, f32)] = &[(15.0, 9.0), (15.0, 17.0), (21.0, 13.0)];

pub fn build_icon(icon: Icon, b: &mut IconBuilder) {
    match icon {
        Icon::BrandMark => {
            b.rounded_rect_styled(3.0, 3.0, 18.0, 18.0, 4.2, false, 1.6, 0.55);
            b.circle(8.5, 8.5, 2.25, true);
            b.line_styled(7.0, 15.5, 17.0, 15.5, 1.8, 0.78);
        }
        Icon::Play => {
            b.filled_poly(PLAY_TRI, 0.75);
        }
        Icon::Pause => {
            b.rounded_rect(6.0, 5.0, 4.0, 14.0, 1.2, true);
            b.rounded_rect(14.0, 5.0, 4.0, 14.0, 1.2, true);
        }
        Icon::Next => {
            b.filled_poly(NEXT_TRI, 0.7);
            b.rounded_rect(16.0, 5.0, 3.0, 14.0, 1.2, true);
        }
        Icon::Prev => {
            b.filled_poly(PREV_TRI, 0.7);
            b.rounded_rect(5.0, 5.0, 3.0, 14.0, 1.2, true);
        }
        Icon::Volume => {
            b.filled_poly(SPEAKER_CONE, 0.0);
            b.arc(12.6, 12.0, 4.2, -0.79, 0.79);
            b.arc(12.5, 12.0, 8.0, -0.76, 0.76);
        }
        Icon::Mute => {
            b.filled_poly(SPEAKER_CONE, 0.0);
            b.line(16.0, 9.5, 21.0, 14.5);
            b.line(21.0, 9.5, 16.0, 14.5);
        }
        Icon::Search => {
            b.circle(10.5, 10.5, 6.0, false);
            b.line(15.0, 15.0, 20.0, 20.0);
        }
        Icon::Shuffle => {
            b.line(3.0, 7.0, 6.5, 7.0);
            b.cubic((6.5, 7.0), (8.5, 7.0), (9.5, 8.0), (11.0, 10.5));
            b.line(11.0, 10.5, 13.0, 13.5);
            b.cubic((13.0, 13.5), (14.5, 16.0), (15.5, 17.0), (17.5, 17.0));
            b.line(17.5, 17.0, 21.0, 17.0);
            b.polyline(&[(18.0, 14.0), (21.0, 17.0), (18.0, 20.0)], false);

            b.line(3.0, 17.0, 6.5, 17.0);
            b.cubic((6.5, 17.0), (7.9, 17.0), (8.8, 16.5), (9.7, 15.4));
            b.cubic((14.3, 8.6), (15.2, 7.5), (16.1, 7.0), (17.5, 7.0));
            b.line(17.5, 7.0, 21.0, 7.0);
            b.polyline(&[(18.0, 4.0), (21.0, 7.0), (18.0, 10.0)], false);
        }
        Icon::Repeat | Icon::RepeatOne => {
            b.line(4.0, 12.0, 4.0, 10.0);
            b.arc(7.0, 10.0, 3.0, PI, 1.5 * PI);
            b.line(7.0, 7.0, 20.0, 7.0);
            b.polyline(&[(17.0, 4.0), (20.0, 7.0), (17.0, 10.0)], false);

            b.line(20.0, 12.0, 20.0, 14.0);
            b.arc(17.0, 14.0, 3.0, 0.0, 0.5 * PI);
            b.line(17.0, 17.0, 4.0, 17.0);
            b.polyline(&[(7.0, 20.0), (4.0, 17.0), (7.0, 14.0)], false);

            if matches!(icon, Icon::RepeatOne) {
                b.polyline_styled(
                    &[(11.2, 10.6), (12.4, 10.0), (12.4, 14.0)],
                    false,
                    1.55,
                    1.0,
                );
            }
        }
        Icon::Mix => {
            b.cubic((12.0, 12.0), (10.0, 9.3), (8.4, 8.0), (6.5, 8.0));
            b.arc(6.5, 12.0, 4.0, 0.5 * PI, 1.5 * PI);
            b.cubic((6.5, 16.0), (8.4, 16.0), (10.0, 14.7), (12.0, 12.0));

            b.cubic((12.0, 12.0), (14.0, 14.7), (15.6, 16.0), (17.5, 16.0));
            b.arc(17.5, 12.0, 4.0, -0.5 * PI, 0.5 * PI);
            b.cubic((17.5, 8.0), (15.6, 8.0), (14.0, 9.3), (12.0, 12.0));
        }
        Icon::Remove => {
            b.line(7.0, 7.0, 17.0, 17.0);
            b.line(17.0, 7.0, 7.0, 17.0);
        }
        Icon::Note => {
            b.polyline(&[(9.0, 17.5), (9.0, 6.0), (19.0, 4.0), (19.0, 15.5)], false);
            b.circle(6.5, 17.5, 2.5, true);
            b.circle(16.5, 15.5, 2.5, true);
        }
        Icon::Plus => {
            b.line(12.0, 5.0, 12.0, 19.0);
            b.line(5.0, 12.0, 19.0, 12.0);
        }
        Icon::Home => {
            b.polyline(
                &[
                    (4.0, 10.5),
                    (12.0, 4.0),
                    (20.0, 10.5),
                    (20.0, 20.0),
                    (15.0, 20.0),
                    (15.0, 14.5),
                    (9.0, 14.5),
                    (9.0, 20.0),
                    (4.0, 20.0),
                ],
                true,
            );
        }
        Icon::Artist => {
            b.circle(12.0, 8.5, 3.8, false);
            b.cubic((4.5, 20.0), (5.9, 16.4), (8.7, 14.6), (12.0, 14.6));
            b.cubic((12.0, 14.6), (15.3, 14.6), (18.1, 16.4), (19.5, 20.0));
        }
        Icon::Album => {
            b.circle(12.0, 12.0, 8.5, false);
            b.circle(12.0, 12.0, 2.3, false);
        }
        Icon::Star => {
            b.polyline(STAR_PTS, true);
        }
        Icon::Starred => {
            b.filled_poly(STAR_PTS, 0.75);
        }
        Icon::Radio => {
            b.circle(12.0, 12.0, 1.8, false);
            b.arc(12.0, 12.0, 5.4, 0.75 * PI, 1.25 * PI);
            b.arc(12.0, 12.0, 5.4, -0.25 * PI, 0.25 * PI);
            b.arc(12.0, 12.0, 9.3, 0.75 * PI, 1.25 * PI);
            b.arc(12.0, 12.0, 9.3, -0.25 * PI, 0.25 * PI);
        }
        Icon::Playlist => {
            b.line(4.0, 6.0, 15.0, 6.0);
            b.line(4.0, 11.0, 15.0, 11.0);
            b.line(4.0, 16.0, 10.0, 16.0);
            b.line(18.0, 8.0, 18.0, 16.5);
            b.circle(16.0, 16.5, 2.0, true);
        }
        Icon::Back => {
            b.polyline(&[(14.5, 6.0), (8.5, 12.0), (14.5, 18.0)], false);
        }
        Icon::Forward => {
            b.polyline(&[(9.5, 6.0), (15.5, 12.0), (9.5, 18.0)], false);
        }
        Icon::More => {
            b.circle(5.5, 12.0, 1.7, true);
            b.circle(12.0, 12.0, 1.7, true);
            b.circle(18.5, 12.0, 1.7, true);
        }
        Icon::Grip => {
            for &y in &[6.0, 12.0, 18.0] {
                b.circle(9.0, y, 1.6, true);
                b.circle(15.0, y, 1.6, true);
            }
        }
        Icon::Queue => {
            b.line(4.0, 6.0, 16.0, 6.0);
            b.line(4.0, 11.0, 16.0, 11.0);
            b.line(4.0, 16.0, 11.0, 16.0);
            b.filled_poly(QUEUE_TRI, 0.0);
        }
        Icon::PlayNext => {
            b.line(4.0, 7.0, 13.0, 7.0);
            b.line(4.0, 12.0, 13.0, 12.0);
            b.line(4.0, 17.0, 9.0, 17.0);
            b.filled_poly(PLAY_NEXT_TRI, 0.0);
        }
        Icon::Expand => {
            b.polyline(&[(15.0, 4.0), (20.0, 4.0), (20.0, 9.0)], false);
            b.polyline(&[(9.0, 20.0), (4.0, 20.0), (4.0, 15.0)], false);
            b.line(20.0, 4.0, 14.0, 10.0);
            b.line(4.0, 20.0, 10.0, 14.0);
        }
        Icon::Grid => {
            b.rounded_rect(4.0, 4.0, 6.0, 6.0, 1.0, false);
            b.rounded_rect(14.0, 4.0, 6.0, 6.0, 1.0, false);
            b.rounded_rect(4.0, 14.0, 6.0, 6.0, 1.0, false);
            b.rounded_rect(14.0, 14.0, 6.0, 6.0, 1.0, false);
        }
        Icon::List => {
            b.line(8.0, 6.0, 20.0, 6.0);
            b.line(8.0, 12.0, 20.0, 12.0);
            b.line(8.0, 18.0, 20.0, 18.0);
            b.circle(4.0, 6.0, 1.0, true);
            b.circle(4.0, 12.0, 1.0, true);
            b.circle(4.0, 18.0, 1.0, true);
        }
        Icon::Theme => {
            b.circle(12.0, 12.0, 8.5, false);
            b.filled_half_disk(12.0, 12.0, 8.5, true);
        }
        Icon::Eye => {
            b.cubic((2.5, 12.0), (6.0, 5.5), (9.0, 5.5), (12.0, 5.5));
            b.cubic((12.0, 5.5), (15.0, 5.5), (18.0, 5.5), (21.5, 12.0));
            b.cubic((21.5, 12.0), (18.0, 18.5), (15.0, 18.5), (12.0, 18.5));
            b.cubic((12.0, 18.5), (9.0, 18.5), (6.0, 18.5), (2.5, 12.0));
            b.circle(12.0, 12.0, 2.5, false);
        }
        Icon::EyeOff => {
            b.line(3.0, 3.0, 21.0, 21.0);
            b.arc(12.0, 12.0, 2.5, 0.25 * PI, 1.25 * PI);
            b.cubic((6.5, 6.8), (4.4, 8.3), (2.5, 12.0), (2.5, 12.0));
            b.cubic((2.5, 12.0), (6.0, 18.5), (9.0, 18.5), (12.0, 18.5));
            b.cubic((12.0, 18.5), (13.9, 18.5), (15.6, 18.0), (17.0, 17.2));
            b.cubic((9.8, 5.8), (10.5, 5.6), (11.2, 5.5), (12.0, 5.5));
            b.cubic((12.0, 5.5), (18.0, 5.5), (21.5, 12.0), (21.5, 12.0));
            b.cubic((21.5, 12.0), (20.8, 13.3), (19.9, 14.4), (19.0, 15.3));
        }
        Icon::Check => {
            b.polyline(&[(5.0, 12.5), (10.0, 17.5), (19.0, 7.0)], false);
        }
    }
}

pub fn draw_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    icon: Icon,
    x: f32,
    y: f32,
    size_px: u16,
    color: u32,
) {
    text.draw_icon_with(dl, icon as u32, x, y, size_px, color, |b| {
        build_icon(icon, b);
    });
}

#[allow(clippy::too_many_arguments)]
pub fn draw_icon_centered(
    text: &mut TextEngine,
    dl: &mut DrawList,
    icon: Icon,
    cx: f32,
    cy: f32,
    logical_size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, icon as u32, cx, cy, logical_size, scale, color, |b| {
        build_icon(icon, b);
    });
}

#[cfg(test)]
pub fn rasterize(icon: Icon, size_px: u16) -> Vec<u8> {
    let mut b = IconBuilder::new();
    build_icon(icon, &mut b);
    rasterize_prims(&b.finish(), size_px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_rasterizes_with_non_trivial_coverage() {
        for &size in &[16u16, 24u16] {
            let total = (size as usize) * (size as usize);
            for &icon in ALL_ICONS {
                let bmp = rasterize(icon, size);
                assert_eq!(bmp.len(), total, "{icon:?}@{size} wrong bitmap length");
                let lit = bmp.iter().filter(|&&a| a > 0).count();
                let solid = bmp.iter().filter(|&&a| a == 255).count();
                assert!(
                    lit > 0,
                    "{icon:?}@{size} produced blank bitmap (0 lit pixels)"
                );
                assert!(
                    solid < total,
                    "{icon:?}@{size} produced solid-filled bitmap ({solid}/{total})"
                );
                let ratio = lit as f32 / total as f32;
                assert!(
                    (0.02..=0.85).contains(&ratio),
                    "{icon:?}@{size} suspicious coverage ratio {ratio:.3}"
                );
            }
        }
    }

    #[test]
    fn brand_mark_preserves_multi_level_opacity() {
        let bmp = rasterize(Icon::BrandMark, 24);
        let has_mid = bmp.iter().any(|&a| (100..=180).contains(&a));
        let has_full = bmp.contains(&255);
        assert!(has_mid, "BrandMark should preserve frame opacity (~0.55)");
        assert!(has_full, "BrandMark should have solid LED dot");
    }
}
