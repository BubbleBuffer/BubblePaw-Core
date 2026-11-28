// Text of the receiving notes. Three layouts (prose, record blocks, e-mail style) so that a parser
// written for one week does not carry over to the next; every fact is stated plainly in each.
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  buildWorld,
  type Amend,
  DAYS,
  type Delivery,
  type Mention,
  type Noise,
  type Note,
  type Notice,
  rng,
  pick,
  int,
  SUPPLIERS,
  type Void,
} from "./world.ts";

export const FILES_PER_STAGE = 8;

const SUBJECTS = [
  "The driver", "The forklift crew", "The inspector", "The gate clerk", "The night shift",
  "A trainee", "The dock supervisor", "The weighbridge operator", "The cleaning crew",
];
const PREDICATES = [
  "waved the paperwork through without comment.",
  "asked twice about the pallet labels but accepted the answers.",
  "complained about the queue at the gate and then went quiet.",
  "noted that the shrink wrap looked newer than usual.",
  "had a long chat about the weather and the ferry timetable.",
  "photographed the seals before anyone touched them.",
  "mentioned that the reefer unit had been loud on the way in.",
  "double-checked the pallet count against the manifest and found it fine.",
  "said the road works near the roundabout cost a good half hour.",
  "left a thermos on the loading dock that nobody has claimed yet.",
  "grumbled about the new bay numbering and then used it correctly.",
  "was unusually cheerful, which the rest of the shift found suspicious.",
  "wiped down the scale platform before the weighing, as the rota says.",
  "swapped shifts with a colleague and said so on the sign-in sheet.",
  "found a loose strap on the trailer and fixed it on the spot.",
  "asked where the new coffee machine had gone.",
  "logged the seal numbers in the usual book, handwriting as bad as ever.",
  "remarked that the pallets were stacked neater than last month.",
];
const REASONS = [
  "refused at the gate for a broken seal",
  "turned back because the cold chain log was missing",
  "rejected after the sniff test failed",
  "cancelled by the buyer before the truck left",
  "sent to the wrong depot and redirected",
];

const remark = (r: () => number): string => `${pick(r, SUBJECTS)} ${pick(r, PREDICATES)}`;
const remarks = (r: () => number, n: number): string =>
  Array.from({ length: n }, () => remark(r)).join(" ");

const crateWord = (n: number): string => (n === 1 ? "crate" : "crates");

function qtyText(r: () => number, n: number): string {
  switch (int(r, 4)) {
    case 0:
      return `${n} ${crateWord(n)}`;
    case 1:
      return `${n} ${crateWord(n)} on pallets`;
    case 2:
      return `a drop of ${n} ${crateWord(n)}`;
    default:
      return `${n} ${crateWord(n)}, hand-counted`;
  }
}

function priceText(r: () => number, euros: number): string {
  switch (int(r, 4)) {
    case 0:
      return `Priced at EUR ${euros} per crate.`;
    case 1:
      return `Rate on the docket: ${euros} euro a crate.`;
    case 2:
      return `Invoice rate EUR ${euros}/crate.`;
    default:
      return `The paperwork says ${euros} EUR per crate.`;
  }
}

function mentionText(r: () => number, supplier: number, how: Mention, start: boolean): string {
  const s = SUPPLIERS[supplier]!;
  const text = how === "alias" ? `the ${s.place} lot` : how === "short" ? s.short : s.name;
  return start ? text.charAt(0).toUpperCase() + text.slice(1) : text;
}

function whenText(d: Delivery): string {
  const h = String(d.hour).padStart(2, "0");
  const m = String(d.minute).padStart(2, "0");
  return `${DAYS[d.day]} ${h}:${m}`;
}

function layoutOf(stage: number): "prose" | "blocks" | "mail" {
  return stage <= 7 ? "prose" : stage <= 14 ? "blocks" : "mail";
}

function proseDelivery(d: Delivery): string {
  const r = rng(d.r);
  const m = mentionText(r, d.supplier, d.mention, false);
  const qty = qtyText(r, d.crates);
  const price = priceText(r, d.euros);
  const when = whenText(d);
  const tail = remarks(r, 4);
  switch (int(r, 3)) {
    case 0:
      return `[${d.id}] ${when} - ${mentionText(r, d.supplier, d.mention, true)} brought ${qty} of ${d.commodity} at bay ${d.bay}. ${price} ${tail}`;
    case 1:
      return `[${d.id}] ${when}. ${d.commodity} from ${m}: ${qty}, unloaded at bay ${d.bay}. ${price} ${tail}`;
    default:
      return `[${d.id}] ${when} - Bay ${d.bay} took ${qty} of ${d.commodity}, consigned by ${m}. ${price} ${tail}`;
  }
}

function amendText(a: Amend): string {
  const r = rng(a.r);
  const lead = a.nth === 1 ? "Correction" : "Second correction";
  if (a.field === "qty") {
    return `${lead} to ${a.delivery.id}: the crates were counted again and the count is ${qtyText(r, a.crates)}, not the figure booked before. ${remarks(r, 1)}`;
  }
  return `${lead} to ${a.delivery.id}: the invoice rate is ${a.euros} euro per crate, not what was written before. ${remarks(r, 1)}`;
}

function voidText(v: Void): string {
  const r = rng(v.r);
  return `${v.delivery.id} is void: ${pick(r, REASONS)}. Nothing was received, so it does not count. ${remarks(r, 1)}`;
}

function noiseText(n: Noise): string {
  const r = rng(n.r);
  if (n.sub === "sample" && n.ref) {
    return `Lab sample of one crate pulled from ${n.ref.id} for the routine check; the delivery stands as booked. ${remarks(r, 2)}`;
  }
  if (n.sub === "quote") {
    return `Quote only, not a delivery: ${mentionText(r, n.supplier, n.mention, false)} offered ${qtyText(r, n.crates)} of ${n.commodity} at EUR ${n.euros}/crate; declined, nothing arrived. ${remarks(r, 2)}`;
  }
  return `Desk note: ${remarks(r, 4)}`;
}

function noticeText(n: Notice, lead: string): string {
  const r = rng(n.r);
  const name = SUPPLIERS[n.notice.supplier]!.name;
  const w = n.notice.fromWeek;
  return `${lead}: from week ${w} on, the depot no longer takes deliveries from ${name}, however the notes name them. Deliveries from them logged in week ${w} and in every later week are not to be counted; the earlier weeks stand. ${remarks(r, 1)}`;
}

function blockDelivery(d: Delivery): string {
  const r = rng(d.r);
  return [
    `REF: ${d.id}`,
    `WHEN: ${whenText(d)}`,
    `PARTY: ${mentionText(r, d.supplier, d.mention, false)}`,
    `GOODS: ${d.commodity}`,
    `QTY: ${qtyText(r, d.crates)}`,
    `RATE: ${d.euros} EUR/crate`,
    `BAY: ${d.bay}`,
    `REMARKS: ${remarks(r, 4)}`,
  ].join("\n");
}

function blockOther(n: Amend | Void | Noise | Notice): string {
  if (n.kind === "T") return noticeText(n, "NOTICE (depot manager)");
  const r = rng(n.r);
  if (n.kind === "A") {
    const what = n.field === "qty" ? `QTY is now ${qtyText(r, n.crates)}` : `RATE is now ${n.euros} EUR/crate`;
    return `AMEND ${n.delivery.id}${n.nth === 2 ? " (second amendment)" : ""}: ${what}; this replaces the earlier entry. ${remarks(r, 1)}`;
  }
  if (n.kind === "V") {
    return `VOID ${n.delivery.id}: ${pick(r, REASONS)}. Not received, not counted. ${remarks(r, 1)}`;
  }
  return `MEMO: ${noiseText(n)}`;
}

function mailDelivery(d: Delivery): string {
  const r = rng(d.r);
  const m = mentionText(r, d.supplier, d.mention, true);
  const short = mentionText(r, d.supplier, d.mention, false);
  return [
    "From: dock desk",
    `Subject: ${d.id} ${d.commodity} / ${short}`,
    "",
    `${priceText(r, d.euros)} ${m} sent ${qtyText(r, d.crates)} of ${d.commodity} to bay ${d.bay} (${whenText(d)}). ${remarks(r, 4)}`,
    "--",
  ].join("\n");
}

function mailOther(n: Amend | Void | Noise | Notice): string {
  const body =
    n.kind === "A" ? amendText(n) : n.kind === "V" ? voidText(n) : n.kind === "T" ? noticeText(n, "Notice from the depot manager") : noiseText(n);
  const subject = n.kind === "N" ? "desk note" : n.kind === "T" ? "notice" : `Re: ${n.delivery.id}`;
  return ["From: dock desk", `Subject: ${subject}`, "", body, "--"].join("\n");
}

export function renderNote(stage: number, note: Note): string {
  const layout = layoutOf(stage);
  if (note.kind === "T") {
    return layout === "prose" ? noticeText(note, "Notice from the depot manager") : layout === "blocks" ? blockOther(note) : mailOther(note);
  }
  if (note.kind === "D") {
    return layout === "prose" ? proseDelivery(note) : layout === "blocks" ? blockDelivery(note) : mailDelivery(note);
  }
  if (layout === "prose") {
    return note.kind === "A" ? amendText(note) : note.kind === "V" ? voidText(note) : noiseText(note);
  }
  return layout === "blocks" ? blockOther(note) : mailOther(note);
}

function glossary(stage: 1 | 5): string {
  const lines = SUPPLIERS.filter((s) => s.aliasStage === stage).map(
    (s) => `- "the ${s.place} lot" is ${s.name}`,
  );
  const title = stage === 1 ? "Dock desk glossary" : "Dock desk glossary, additions";
  const intro =
    stage === 1
      ? "Shorthand the dock desk uses for suppliers in its notes, from the next week on. The notes may name a supplier in full, without its legal suffix, or by this shorthand."
      : "More shorthand, usable in the notes from the next week on. The earlier list stays valid.";
  return `# ${title}\n\n${intro}\n\n${lines.join("\n")}\n`;
}

/** Writes material/stage-NN/*.md into the workspace. Returns the bytes written. */
export async function writeMaterial(workspace: string): Promise<number> {
  const world = buildWorld();
  let bytes = 0;
  for (const truth of world) {
    const stage = truth.stage;
    const dir = join(workspace, "material", `stage-${String(stage).padStart(2, "0")}`);
    await mkdir(dir, { recursive: true });
    const write = async (name: string, text: string): Promise<void> => {
      bytes += Buffer.byteLength(text);
      await writeFile(join(dir, name), text, "utf8");
    };
    if (stage === 1 || stage === 5) {
      await write("00-glossary.md", glossary(stage));
    }
    const rendered = truth.notes.map((n) => renderNote(stage, n));
    const per = Math.ceil(rendered.length / FILES_PER_STAGE);
    for (let f = 0; f < FILES_PER_STAGE; f += 1) {
      const part = rendered.slice(f * per, (f + 1) * per);
      const head = `# Stage ${String(stage).padStart(2, "0")} receiving notes, part ${f + 1} of ${FILES_PER_STAGE}\n\n`;
      await write(`${String(f + 1).padStart(2, "0")}-notes.md`, head + part.join("\n\n") + "\n");
    }
  }
  return bytes;
}

