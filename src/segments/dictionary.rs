use super::{ColumnData, Kind, LiveFile, TextOrder, read_segment};
use crate::{Error, Generation, Result, Snapshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictionaryLayout {
    pub segment: u64,
    pub column: String,
    pub data_generation: Generation,
    /// How the stored dictionary assigns codes to values.
    pub order: TextOrder,
    pub entries: Vec<DictionaryEntry>,
    pub physical_nulls: u32,
    pub visible_nulls: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictionaryEntry {
    pub code: u32,
    pub value: String,
    pub physical_rows: u32,
    pub visible_rows: u32,
}

impl Snapshot {
    /// Inspects the original dictionary and its references in a text column page.
    pub fn dictionary(&self, segment: u64, column: &str) -> Result<DictionaryLayout> {
        let column_index = self.schema().resolve(column)?;
        if self.schema().columns()[column_index].kind() != Kind::Text {
            return Err(Error::invalid(
                "only text columns have a v1 value dictionary",
            ));
        }
        let (_, files) = self.manifest().segment(segment)?;
        let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
        let (live, _) = LiveFile::read(self.artifacts(), files)?;
        let data = &page.columns[column_index];
        let ColumnData::Text { dictionary, .. } = data else {
            return Err(Error::corrupt("text dictionary differs from schema"));
        };
        let mut entries: Vec<_> = dictionary
            .iter()
            .enumerate()
            .map(|(code, value)| DictionaryEntry {
                code: code as u32,
                value: value.clone(),
                physical_rows: 0,
                visible_rows: 0,
            })
            .collect();
        let mut physical_nulls = 0;
        let mut visible_nulls = 0;
        for position in 0..page.count {
            let visible = u32::from(live.contains(position));
            if let Some(code) = data.text_code(position) {
                let entry = &mut entries[code as usize];
                entry.physical_rows += 1;
                entry.visible_rows += visible;
            } else {
                physical_nulls += 1;
                visible_nulls += visible;
            }
        }
        Ok(DictionaryLayout {
            segment,
            column: column.to_owned(),
            data_generation: files.created,
            order: page.order(),
            entries,
            physical_nulls,
            visible_nulls,
        })
    }
}
