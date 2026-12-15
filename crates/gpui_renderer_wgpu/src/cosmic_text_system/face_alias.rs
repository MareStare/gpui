//! The aliases of the faces in the font database.
//!
//! cosmic-text shapes a span with the face that its own query picks for the
//! family, the weight and the style of the span. In a family with a static
//! face and a variable face that both draw a weight, that face can differ
//! from the face that the text system chose. Each face that the text system
//! loads gets a copy in the database with a family of its own, its alias, so
//! that the query of a span finds only that face.

use super::CosmicTextSystemState;
use cosmic_text::fontdb;

/// The start of the family name of an alias. A real family name starts with
/// no control character.
const ALIAS_PREFIX: &str = "\u{1}gpui face ";

/// Whether `face` is the alias of a face.
pub(super) fn is_alias(face: &fontdb::FaceInfo) -> bool {
    face.families
        .first()
        .is_some_and(|(name, _)| name.starts_with(ALIAS_PREFIX))
}

impl CosmicTextSystemState {
    /// The alias of face `id`, made on the first call. An alias is its own
    /// alias. Gives `None` for a face that is not in the database.
    pub(super) fn face_alias(&mut self, id: fontdb::ID) -> Option<fontdb::ID> {
        if let Some(&alias) = self.face_aliases.get(&id) {
            return Some(alias);
        }
        let face = self.font_system.db().face(id)?;
        if is_alias(face) {
            return Some(id);
        }
        let mut alias = face.clone();
        alias.families = vec![(
            format!("{ALIAS_PREFIX}{id}"),
            fontdb::Language::English_UnitedStates,
        )];
        let alias = self.font_system.db_mut().push_face_info(alias);
        self.face_aliases.insert(id, alias);
        Some(alias)
    }

    /// Removes face `id` and its alias from the database. The fonts that
    /// were loaded from them stay valid.
    pub(super) fn remove_face(&mut self, id: fontdb::ID) {
        let db = self.font_system.db_mut();
        db.remove_face(id);
        if let Some(alias) = self.face_aliases.remove(&id) {
            db.remove_face(alias);
        }
    }
}
