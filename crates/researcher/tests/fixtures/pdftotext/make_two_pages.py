"""Write two-pages.pdf: two pages of Helvetica text, written by hand so the
repository carries no third-party paper. Run from this directory."""

LINES = [
    "This is page one of a hand-written test PDF for researcher. " * 8,
    "Page two holds a second line of text so pdftotext emits two form feeds. " * 8,
]


def main():
    objs = ["<< /Type /Catalog /Pages 2 0 R >>"]
    kids = " ".join(f"{3 + 2 * i} 0 R" for i in range(len(LINES)))
    objs.append(f"<< /Type /Pages /Kids [{kids}] /Count {len(LINES)} >>")
    font_id = 3 + 2 * len(LINES)
    for i, line in enumerate(LINES):
        content_id = 4 + 2 * i
        objs.append(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            f"/Resources << /Font << /F1 {font_id} 0 R >> >> /Contents {content_id} 0 R >>"
        )
        rows, row = [], ""
        for word in line.split():
            if len(row) + len(word) > 80:
                rows.append(row)
                row = ""
            row += word + " "
        rows.append(row)
        ops = "BT /F1 11 Tf 72 720 Td 14 TL " + " ".join(f"({r.strip()}) Tj T*" for r in rows) + " ET"
        objs.append(f"<< /Length {len(ops)} >>\nstream\n{ops}\nendstream")
    objs.append("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
    out = "%PDF-1.4\n"
    offsets = []
    for n, obj in enumerate(objs, 1):
        offsets.append(len(out))
        out += f"{n} 0 obj\n{obj}\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n"
    out += "".join(f"{o:010d} 00000 n \n" for o in offsets)
    out += f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    with open("two-pages.pdf", "w") as f:
        f.write(out)


if __name__ == "__main__":
    main()
