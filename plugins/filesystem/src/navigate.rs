//! Entering a folder. Nothing outside Manifold is involved: the answer to
//! "enter this folder" is "now look inside it", which the core passes to the
//! client as a browse outcome. It is still an integrator so that an action is
//! offered only when something exists that can carry it out.

use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::files;

pub struct Navigate;

impl Integrator for Navigate {
    fn name(&self) -> &str {
        "navigate"
    }

    fn can_run(&self, item: &Item, action: &Action) -> bool {
        action.id == files::ACTION_ENTER && files::is_folder(item) && files::path_of(item).is_some()
    }

    /// Browse the folder's *path*, which is what the files provider lists,
    /// even for an item that has some other id.
    fn run(&self, item: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        files::path_of(item)
            .map(|p| Outcome::Browse(p.to_string()))
            .ok_or_else(|| "this folder has no path".to_string())
    }
}
