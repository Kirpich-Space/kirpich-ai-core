"""CSV по сериям bench.py. Отсутствующие показания не считаются нулями."""
import csv
import json
from pathlib import Path
from statistics import median
import sys


def summarize(path, case, rows):
    def values(field):
        return [r[field] for r in rows if r.get(field) is not None]

    def stat(key, op=median):
        vs = values(key)
        return round(op(vs), 3) if vs else None

    draft = sum(values("draft_n"))
    accepted = sum(values("draft_n_accepted"))
    return dict(series=path.name, case=case, n=len(rows),
                ttft_s=stat("ttft"), ttft_max_s=stat("ttft", max),
                visible_s=stat("visible"), visible_n=len(values("visible")),
                prompt_tps=stat("prompt_per_second"), gen_tps=stat("predicted_per_second"),
                gen_min=stat("predicted_per_second", min), gen_max=stat("predicted_per_second", max),
                output_tokens=stat("predicted_n"), e2e_tps=stat("e2e"),
                median_s=stat("wall"), worst_s=stat("wall", max),
                acceptance_pct=round(100*accepted/draft, 2) if draft else None,
                cpu_pct=stat("cpu_pct"), gpu_pct=stat("gpu_pct"),
                rss_mib=stat("rss_mib", max), vram_mib=stat("vram_mib", max),
                cpu_c=stat("cpu_c", max), gpu_c=stat("gpu_c", max),
                length_stops=values("finish").count("length"))


def main():
    writer = None
    for series in sys.argv[1:]:
        path = Path(series)
        rows = [json.loads(s) for s in (path/"results.jsonl").read_text().splitlines()]
        for case in dict.fromkeys(r['case'] for r in rows):
            row = summarize(path, case, [r for r in rows if r['case'] == case])
            if not writer:
                writer = csv.DictWriter(sys.stdout, fieldnames=row)
                writer.writeheader()
            writer.writerow(row)


if __name__ == '__main__':
    main()
