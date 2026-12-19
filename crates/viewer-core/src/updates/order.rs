//! Retained order is persistent so a change can be staged without cloning
//! earlier turns. Only the selected suffix participates in the splice.
use super::{OrderEdit, position};
use imbl::Vector;
use std::collections::BTreeSet;

#[derive(Clone, Default)]
pub(super) struct Order {
  ids: Vector<String>,
  pub bytes: usize,
}

impl Order {
  pub fn snapshot(&self) -> Vec<String> {
    self.ids.iter().cloned().collect()
  }

  pub fn len(&self) -> usize {
    self.ids.len()
  }

  pub fn replace(
    &mut self,
    next: Vec<String>,
    suffix: Option<usize>,
    removed: &mut BTreeSet<String>,
  ) -> Option<OrderEdit> {
    let mut tail = Vec::new();
    while let Some(id) = self.ids.back() {
      if suffix.is_some_and(|start| position(id).is_some_and(|i| i < start)) {
        break;
      }
      let id = self.ids.pop_back().unwrap();
      self.bytes -= cost(&id);
      removed.insert(id.clone());
      tail.push(id);
    }
    tail.reverse();
    let mut edit = OrderEdit::between(&tail, &next);
    if let Some(edit) = &mut edit {
      edit.start += self.ids.len();
    }
    self.bytes += next.iter().map(|id| cost(id)).sum::<usize>();
    self.ids.extend(next);
    edit
  }
}

fn cost(id: &str) -> usize {
  id.len() + std::mem::size_of::<String>()
}
