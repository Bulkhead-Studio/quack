// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! View models for the Photo Screen Saver overlay (`QuackScreensaverOverlay`) and setup sheet.

use slint::Image;

/// One album row in the Screen Saver setup sheet (`QuackScreensaverSetupOverlay`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScreensaverAlbumView {
    pub id: String,
    pub label: String,
    pub photo_count: i32,
    pub cover: Image,
    pub selected: bool,
    pub status: String,
    pub removable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeighborDir {
    Prev,
    Next,
}

/// One decoded slide slot (single full-bleed or Smart Diptych) in `QuackScreensaverOverlay`.
#[derive(Debug, Clone)]
pub struct ScreensaverSlideSlotView {
    pub image: Image,
    pub image_secondary: Image,
    pub diptych: bool,
    pub caption: String,
    pub album_label: String,
    pub memory_badge: String,
    pub focal_x: f32,
    pub focal_y: f32,
    pub focal_x_secondary: f32,
    pub focal_y_secondary: f32,
    pub start_scale: f32,
    pub end_scale: f32,
    pub start_x: f32,
    pub end_x: f32,
    pub start_y: f32,
    pub end_y: f32,
}

impl Default for ScreensaverSlideSlotView {
    fn default() -> Self {
        Self {
            image: Image::default(),
            image_secondary: Image::default(),
            diptych: false,
            caption: String::new(),
            album_label: String::new(),
            memory_badge: String::new(),
            focal_x: 0.5,
            focal_y: 0.35,
            focal_x_secondary: 0.5,
            focal_y_secondary: 0.35,
            start_scale: 1.0,
            end_scale: 1.0,
            start_x: 0.0,
            end_x: 0.0,
            start_y: 0.0,
            end_y: 0.0,
        }
    }
}
