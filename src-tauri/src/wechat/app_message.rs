use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Envelope {
    Msg { appmsg: AppMessage },
    Appmsg(AppMessage),
}

#[derive(Deserialize)]
pub(super) struct AppMessage {
    #[serde(rename = "type")]
    kind: Option<String>,
    title: Option<String>,
    des: Option<String>,
    appattach: Option<Attachment>,
    totallen: Option<String>,
}

#[derive(Deserialize)]
struct Attachment {
    totallen: Option<String>,
}

impl AppMessage {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut xml = quick_xml::de::Deserializer::from_str(text.trim());
        let (Envelope::Msg { appmsg } | Envelope::Appmsg(appmsg)) =
            Envelope::deserialize(&mut xml).ok()?;
        xml.is_empty().then_some(appmsg)
    }

    pub(super) fn kind(&self) -> Option<i64> {
        text(&self.kind)?.parse().ok()
    }

    pub(super) fn title(&self) -> Option<&str> {
        text(&self.title)
    }

    pub(super) fn description(&self) -> Option<&str> {
        text(&self.des)
    }

    pub(super) fn file_size(&self) -> Option<u64> {
        self.appattach
            .as_ref()
            .and_then(|attachment| text(&attachment.totallen))
            .and_then(|size| size.parse().ok())
            .or_else(|| text(&self.totallen)?.parse().ok())
    }
}

fn text(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}
