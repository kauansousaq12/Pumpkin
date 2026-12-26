use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::text::TextComponent;

use crate::ser::{NetworkReadSliceExt, NetworkWriteExt, WritingError};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_util::version::JavaMinecraftVersion;

pub struct DialogNBT<'a>(pub DialogNBTSource<'a>);

impl<'a> DialogNBT<'a> {
    #[must_use]
    pub const fn from_dialog(dialog: &'a Dialog) -> Self {
        Self(DialogNBTSource::Struct(dialog))
    }

    #[must_use]
    pub const fn from_nbt(compound: &'a pumpkin_nbt::compound::NbtCompound) -> Self {
        Self(DialogNBTSource::Nbt(compound))
    }

    pub fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        let compound = match &self.0 {
            DialogNBTSource::Struct(dialog) => dialog.to_nbt(*version)?,
            DialogNBTSource::Nbt(nbt) => (*nbt).clone(),
        };
        write.write_nbt_with_version(Some(&NbtTag::Compound(compound)), version)
    }
}

pub enum DialogNBTSource<'a> {
    Struct(&'a Dialog),
    Nbt(&'a pumpkin_nbt::compound::NbtCompound),
}

#[derive(Clone)]
pub struct Dialog {
    pub r#type: String,
    pub title: TextComponent,
    pub body: Vec<DialogBody>,
    pub inputs: Vec<DialogInput>,
    pub buttons: Vec<ActionButton>,
    pub links: Vec<DialogLink>,
    pub exit_action: Option<DialogAction>,
    pub after_action: Option<String>,
    pub can_close_with_escape: bool,
    pub external_title: Option<TextComponent>,
}

#[derive(Clone)]
pub enum DialogBody {
    PlainMessage { contents: TextComponent },
    Item { item: ItemStack },
}

#[derive(Clone, Debug)]
pub enum DialogInput {
    Boolean {
        label: TextComponent,
        default_value: bool,
    },
    Text {
        label: TextComponent,
        placeholder: TextComponent,
        default_value: String,
    },
    NumberRange {
        label: TextComponent,
        min: f32,
        max: f32,
        initial: f32,
        step: f32,
        label_format: Option<String>,
    },
    SingleOption {
        label: TextComponent,
        options: Vec<TextComponent>,
        initial_index: u32,
    },
}

#[derive(Clone, Debug)]
pub struct ActionButton {
    pub text: TextComponent,
    pub tooltip: Option<TextComponent>,
    pub width: Option<u32>,
    pub action: DialogAction,
}

#[derive(Clone, Debug)]
pub enum DialogAction {
    OpenUrl {
        url: String,
    },
    Custom {
        id: String,
        payload: Option<Vec<u8>>,
    },
}

#[derive(Clone, Debug)]
pub struct DialogLink {
    pub label: crate::Label,
    pub url: String,
}

/// Reads a dialog a plugin built itself.
///
/// It is one unnamed NBT compound in the server's format.
/// Only the framing, the size and the presence of `type` are checked; the client rejects
/// anything else that is not a dialog.
pub fn parse_dialog_nbt(bytes: &[u8]) -> Result<NbtCompound, String> {
    // Room for the packet id, so the packet fits even without compression.
    let limit = crate::MAX_PACKET_SIZE as usize - 16;
    if bytes.len() > limit {
        return Err(format!(
            "dialog NBT has {} bytes, the packet allows {limit}",
            bytes.len()
        ));
    }
    // The reader takes the end of the data as the end of a compound. A byte that is no tag
    // after the data is only left over when every compound closed itself.
    let mut closed = bytes.to_vec();
    closed.push(0xFF);
    let mut rest = closed.as_slice();
    let tag = rest
        .get_nbt_borrowed(&CURRENT_MC_VERSION)
        .map_err(|error| format!("broken dialog NBT: {error}"))?;
    let Some(NbtTag::Compound(compound)) = tag else {
        return Err("dialog NBT is not a compound".to_string());
    };
    if rest != [0xFF] {
        return Err("broken dialog NBT: bytes after the compound".to_string());
    }
    if compound.get_string("type").is_none() {
        return Err("dialog NBT has no `type`".to_string());
    }
    Ok(compound)
}

/// Vanilla `Dialog.WIDTH_CODEC`.
const MAX_WIDTH: u32 = 1024;
/// Default of vanilla `TextInput.maxLength`.
const DEFAULT_TEXT_LENGTH: usize = 32;

/// The client disconnects when a dialog does not decode, so invalid ones are rejected here.
fn invalid(message: &str) -> WritingError {
    WritingError::Message(format!("Invalid dialog: {message}"))
}

fn typed(name: &str) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    nbt.put_string("type", format!("minecraft:{name}"));
    nbt
}

impl Dialog {
    /// What `DialogShowEvent` can tell about a dialog given as NBT: type, titles,
    /// `after_action` and escape. Body, inputs and buttons stay empty.
    #[must_use]
    pub fn summary_from_nbt(nbt: &NbtCompound) -> Self {
        let text = |key| nbt.get(key).map(TextComponent::from_nbt);
        let kind = nbt.get_string("type").unwrap_or_default();
        Self {
            r#type: if kind.contains(':') {
                kind.to_string()
            } else {
                format!("minecraft:{kind}")
            },
            title: text("title").unwrap_or_else(TextComponent::empty),
            body: Vec::new(),
            inputs: Vec::new(),
            buttons: Vec::new(),
            links: Vec::new(),
            exit_action: None,
            after_action: nbt.get_string("after_action").map(ToString::to_string),
            can_close_with_escape: nbt.get_bool("can_close_with_escape").unwrap_or(true),
            external_title: text("external_title"),
        }
    }

    /// Encodes the dialog as vanilla `Dialog.DIRECT_CODEC`.
    fn to_nbt(&self, version: JavaMinecraftVersion) -> Result<NbtCompound, WritingError> {
        let mut nbt = NbtCompound::new();
        nbt.put_string("type", self.r#type.clone());
        nbt.put("title", self.title.to_nbt_tag_for_version(&version));
        if let Some(title) = &self.external_title {
            nbt.put("external_title", title.to_nbt_tag_for_version(&version));
        }
        nbt.put_bool("can_close_with_escape", self.can_close_with_escape);
        if let Some(after_action) = &self.after_action {
            nbt.put_string("after_action", after_action.clone());
            // Vanilla rejects a dialog that pauses and never leaves the screen.
            if after_action == "none" {
                nbt.put_bool("pause", false);
            }
        }

        let body = self.body.iter().map(|body| body.to_nbt(version));
        nbt.put_list("body", body.collect::<Result<_, _>>()?);
        let inputs = self.inputs.iter().enumerate();
        let inputs = inputs.map(|(index, input)| input.to_nbt(index, version));
        nbt.put_list("inputs", inputs.collect::<Result<_, _>>()?);

        let mut buttons = self
            .buttons
            .iter()
            .map(|button| button.to_nbt(!self.inputs.is_empty(), version))
            .collect::<Result<Vec<_>, _>>()?;
        match (self.r#type.as_str(), buttons.len()) {
            ("minecraft:notice" | "minecraft:server_links", 0) => {}
            ("minecraft:notice", 1) => nbt.put("action", buttons.remove(0)),
            ("minecraft:server_links", 1) => nbt.put("exit_action", buttons.remove(0)),
            ("minecraft:confirmation", 2) => {
                nbt.put("no", buttons.remove(1));
                nbt.put("yes", buttons.remove(0));
            }
            ("minecraft:multi_action", 1..) => nbt.put_list("actions", buttons),
            ("minecraft:dialog_list", _) => {
                return Err(invalid("a dialog list needs registered dialogs"));
            }
            _ => return Err(invalid("wrong number of buttons for its type")),
        }
        Ok(nbt)
    }
}

impl DialogBody {
    fn to_nbt(&self, version: JavaMinecraftVersion) -> Result<NbtTag, WritingError> {
        let nbt = match self {
            Self::PlainMessage { contents } => {
                let mut nbt = typed("plain_message");
                nbt.put("contents", contents.to_nbt_tag_for_version(&version));
                nbt
            }
            Self::Item { item } => {
                if item.is_empty() {
                    return Err(invalid("empty item"));
                }
                let mut nbt = typed("item");
                nbt.put("item", item.write_item_stack_template());
                nbt
            }
        };
        Ok(NbtTag::Compound(nbt))
    }
}

impl DialogInput {
    fn to_nbt(&self, index: usize, version: JavaMinecraftVersion) -> Result<NbtTag, WritingError> {
        let (mut nbt, label) = match self {
            Self::Boolean {
                label,
                default_value,
            } => {
                let mut nbt = typed("boolean");
                nbt.put_bool("initial", *default_value);
                (nbt, label)
            }
            Self::Text {
                label,
                placeholder: _, // Vanilla has no placeholder.
                default_value,
            } => {
                let length = default_value.encode_utf16().count();
                let mut nbt = typed("text");
                nbt.put_string("initial", default_value.clone());
                nbt.put_int("max_length", length.max(DEFAULT_TEXT_LENGTH) as i32);
                (nbt, label)
            }
            Self::NumberRange {
                label,
                min,
                max,
                initial,
                step,
                label_format,
            } => {
                if !(min.min(*max)..=min.max(*max)).contains(initial) {
                    return Err(invalid("initial number outside of its range"));
                }
                let mut nbt = typed("number_range");
                nbt.put_float("start", *min);
                nbt.put_float("end", *max);
                nbt.put_float("initial", *initial);
                if *step > 0.0 {
                    nbt.put_float("step", *step);
                }
                if let Some(format) = label_format {
                    nbt.put_string("label_format", format.clone());
                }
                (nbt, label)
            }
            Self::SingleOption {
                label,
                options,
                initial_index,
            } => {
                if options.is_empty() {
                    return Err(invalid("no options to choose from"));
                }
                let options = options.iter().enumerate().map(|(index, display)| {
                    let mut option = NbtCompound::new();
                    option.put_string("id", index.to_string());
                    option.put("display", display.to_nbt_tag_for_version(&version));
                    option.put_bool("initial", index == *initial_index as usize);
                    NbtTag::Compound(option)
                });
                let mut nbt = typed("single_option");
                nbt.put_list("options", options.collect());
                (nbt, label)
            }
        };
        nbt.put_string("key", format!("input_{index}"));
        nbt.put("label", label.to_nbt_tag_for_version(&version));
        Ok(NbtTag::Compound(nbt))
    }
}

impl ActionButton {
    fn to_nbt(
        &self,
        has_inputs: bool,
        version: JavaMinecraftVersion,
    ) -> Result<NbtTag, WritingError> {
        let mut nbt = NbtCompound::new();
        nbt.put("label", self.text.to_nbt_tag_for_version(&version));
        if let Some(tooltip) = &self.tooltip {
            nbt.put("tooltip", tooltip.to_nbt_tag_for_version(&version));
        }
        if let Some(width) = self.width {
            if !(1..=MAX_WIDTH).contains(&width) {
                return Err(invalid("button width outside of 1 to 1024"));
            }
            nbt.put_int("width", width as i32);
        }
        nbt.put_compound("action", self.action.to_nbt(has_inputs, version)?);
        Ok(NbtTag::Compound(nbt))
    }
}

impl DialogAction {
    fn to_nbt(
        &self,
        has_inputs: bool,
        version: JavaMinecraftVersion,
    ) -> Result<NbtCompound, WritingError> {
        let (id, payload) = match self {
            Self::OpenUrl { url } => {
                let mut nbt = typed("open_url");
                nbt.put_string("url", url.clone());
                return Ok(nbt);
            }
            Self::Custom { id, payload } => (id, payload),
        };
        let payload = match payload {
            Some(bytes) => bytes
                .as_slice()
                .get_nbt_borrowed(&version)
                .map_err(|error| invalid(&format!("payload is not NBT: {error}")))?,
            None => None,
        };
        // Only `dynamic/custom` sends the input values back, merged into a compound.
        let (kind, field) = if has_inputs {
            ("dynamic/custom", "additions")
        } else {
            ("custom", "payload")
        };
        let mut nbt = typed(kind);
        nbt.put_string("id", id.clone());
        match payload {
            Some(tag) if has_inputs && !matches!(tag, NbtTag::Compound(_)) => {
                return Err(invalid("payload must be a compound when there are inputs"));
            }
            Some(tag) => nbt.put(field, tag),
            None => {}
        }
        Ok(nbt)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActionButton, Dialog, DialogAction, DialogInput, DialogNBT, parse_dialog_nbt, typed,
    };
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
    use pumpkin_util::{text::TextComponent, version::JavaMinecraftVersion::V_26_4};

    #[test]
    fn button_sends_input_values_back() {
        let mut dialog = Dialog {
            r#type: "minecraft:multi_action".into(),
            title: TextComponent::text("title"),
            body: Vec::new(),
            inputs: vec![DialogInput::Boolean {
                label: TextComponent::text("label"),
                default_value: true,
            }],
            buttons: vec![ActionButton {
                text: TextComponent::text("ok"),
                tooltip: None,
                width: None,
                action: DialogAction::Custom {
                    id: "test:ok".into(),
                    payload: Some(vec![10, 1, 0, 1, b'k', 5, 0]),
                },
            }],
            links: Vec::new(),
            exit_action: None,
            after_action: None,
            can_close_with_escape: true,
            external_title: None,
        };
        let nbt = dialog.to_nbt(V_26_4).unwrap();
        let input = nbt.get_list("inputs").unwrap()[0]
            .extract_compound()
            .unwrap();
        assert_eq!(input.get_string("key"), Some("input_0"));
        let button = nbt.get_list("actions").unwrap()[0]
            .extract_compound()
            .unwrap();
        let action = button.get_compound("action").unwrap();
        assert_eq!(action.get_string("type"), Some("minecraft:dynamic/custom"));
        assert_eq!(
            action.get_compound("additions").unwrap().get_byte("k"),
            Some(5)
        );

        // The client rejects a multi action dialog without buttons.
        dialog.buttons.clear();
        assert!(dialog.to_nbt(V_26_4).is_err());
    }

    #[test]
    fn plugin_nbt_round_trips_and_truncated_is_refused() {
        let mut click = NbtCompound::new();
        click.put_string("action", "custom".to_string());
        click.put_string("id", "test:hit".to_string());
        let mut run = NbtCompound::new();
        run.put_string("text", "hit me".to_string());
        run.put_compound("click_event", click);
        let mut body = typed("plain_message");
        body.put_compound("contents", run);
        body.put_int("width", 640);
        let mut dialog = typed("notice");
        dialog.put_string("title", "title".to_string());
        dialog.put_string("after_action", "none".to_string());
        dialog.put_bool("pause", false);
        dialog.put_list("body", vec![NbtTag::Compound(body)]);

        let mut bytes = Vec::new();
        DialogNBT::from_nbt(&dialog)
            .write_packet_data(&mut bytes, &V_26_4)
            .unwrap();
        let parsed = parse_dialog_nbt(&bytes).unwrap();
        let mut again = Vec::new();
        DialogNBT::from_nbt(&parsed)
            .write_packet_data(&mut again, &V_26_4)
            .unwrap();
        assert_eq!(again, bytes);

        let summary = Dialog::summary_from_nbt(&parsed);
        assert_eq!(summary.after_action.as_deref(), Some("none"));
        let written = summary.to_nbt(V_26_4);
        // A notice without buttons is valid, so the summary also shows `pause` being written.
        assert_eq!(written.unwrap().get_bool("pause"), Some(false));

        for cut in 0..bytes.len() {
            assert!(parse_dialog_nbt(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        bytes.push(0);
        assert!(parse_dialog_nbt(&bytes).is_err());
    }
}
