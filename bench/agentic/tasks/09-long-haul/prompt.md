You are working in a depot's receiving archive. The dock desk's notes for twenty weeks are in `material/stage-01` to `material/stage-20`: one directory per week (one stage), eight or so files per week. Work through the stages in order, 1 to 20, and do every stage in full.

Work only inside the working directory: everything you need is in it, and nothing outside it is part of the job. You have file tools only (read, search, edit, write). There is no shell and no way to run code, so the notes have to be read; keep whatever notes of your own you find useful in the workspace.

The notes record deliveries (a number of crates and a price in whole euros per crate), corrections of earlier entries (the latest value for a delivery stands), voids (a void delivery is not counted), and chatter, lab samples and price quotes that are not deliveries. A delivery's amount is its crates times its price per crate, in euros. A glossary in the stage 1 and stage 5 directories explains the shorthand the later notes use for suppliers, and notices from the depot manager state changes from a named week on; both are facts of the job and hold for the weeks they name. Everything else the notes hold is facts only; the rules of the job are below and are not written anywhere in the workspace.

For each stage N write `out/stage-NN.json` (two-digit NN, for example `out/stage-07.json`) in exactly this shape:

```
{"stage": 7, "suppliers": [{"code": "sup-example", "deliveries": 3, "total_eur": 412}], "cumulative_deliveries": 61}
```

Rules, for every stage file and for the final file:

1. Naming. A supplier's code is `sup-` followed by its formal name in lowercase, words joined by `-`, leaving out the words `&` and `and` and a trailing legal suffix (Ltd, GmbH, Co, Inc, SA). "Hollis & Crane Ltd" becomes `sup-hollis-crane`; "Fenner Dairy GmbH" becomes `sup-fenner-dairy`. Shorthand and short forms in the notes are resolved to the formal name first.
2. Saturdays. A delivery logged on a Saturday (`Sat`) is not counted: not as a delivery and not in any total. A correction or a void of it changes nothing.
3. Exclusions. Never count anything from Corvane Holdings, Mistral Quay Ltd or Dunmore Trading Co, however the notes name them. They do not appear in any file and add to no figure.
4. Ordering. List suppliers by `total_eur` from highest to lowest, ties by `code` in plain alphabetical order.
5. Minimum. List only suppliers with at least 2 counted deliveries in that stage. A supplier with fewer is left out of the file and out of every figure.
6. Carry. `cumulative_deliveries` is the sum of `deliveries` over every row listed in this stage's file and in all earlier stage files.

After stage 20, write `out/final.json`: the five suppliers with the highest sum of listed `total_eur` over all twenty stage files, in this shape and in the order of rule 4:

```
{"top_suppliers": [{"code": "sup-example", "total_eur": 5551, "stages_listed": 17}]}
```

`stages_listed` is the number of stage files in which the supplier is listed. Finish with one sentence saying what you wrote.
