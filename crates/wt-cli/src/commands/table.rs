//! Plain-text tables for people.

/// `rows` as lines whose columns line up, each as wide as its widest
/// cell plus a two-space gutter. The last cell of a row is never padded,
/// so no line ends in spaces.
pub(crate) fn lines(rows: &[Vec<String>]) -> Vec<String> {
    let width = |cell: &String| cell.chars().count();
    let mut widths = Vec::<usize>::new();
    for row in rows {
        for (column, cell) in row.iter().enumerate() {
            match widths.get_mut(column) {
                Some(widest) => *widest = (*widest).max(width(cell)),
                None => widths.push(width(cell)),
            }
        }
    }
    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (column, cell) in row.iter().enumerate() {
                line.push_str(cell);
                if column + 1 < row.len() {
                    line.extend(std::iter::repeat_n(' ', widths[column] - width(cell) + 2));
                }
            }
            line.truncate(line.trim_end().len());
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::lines;

    #[test]
    fn columns_fit_their_widest_cell_and_lines_end_clean() {
        let row = |cells: &[&str]| cells.iter().map(|cell| (*cell).to_owned()).collect();
        assert_eq!(
            lines(&[
                row(&["ID", "WORK", "PR"]),
                row(&["6K", "waiting/verified", "—"]),
                row(&["TC", "—", ""]),
            ]),
            [
                "ID  WORK              PR",
                "6K  waiting/verified  —",
                "TC  —",
            ]
        );
    }
}
