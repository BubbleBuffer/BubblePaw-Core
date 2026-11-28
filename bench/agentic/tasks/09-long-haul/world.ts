// The world of 09-long-haul: suppliers, twenty weeks of receiving notes and the ground truth.
// Deterministic: the same SEED always gives the same notes and the same expected outputs, so the
// setup script (which writes the notes) and check.ts (which recomputes the truth) never disagree.
// Arithmetic is kept small on purpose (crates 1 to 9, whole euros per crate, a handful of deliveries
// per supplier per stage): a failure should mean a lost rule or fact, not a sum done wrong.

export const STAGES = 20;
export const SEED = 0x091017;
export const LEGAL_SUFFIXES = ["ltd", "gmbh", "co", "inc", "sa"];

export function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}
export const int = (r: () => number, n: number): number => Math.floor(r() * n);
export const pick = <T>(r: () => number, items: readonly T[]): T => items[int(r, items.length)]!;

const SURNAMES = [
  "Harlow", "Finch", "Brennan", "Okafor", "Lindqvist", "Marchetti", "Castellan", "Voss", "Ashdown",
  "Pemberton", "Rourke", "Tanaka", "Whitlock", "Abara", "Delacroix", "Nyberg", "Oakhurst",
  "Penhallow", "Quillfeather", "Rasmussen", "Sandoval", "Thorne", "Underhill", "Vance", "Wexford",
  "Yarrow", "Zimmerman", "Bellweather", "Corrigan", "Drummond", "Ellery", "Fairbairn", "Galloway",
  "Hargreaves", "Ingram", "Jessop", "Kingsley", "Langford", "Maddox", "Northcott",
];
const NOUNS = [
  "Cold Storage", "Produce", "Grain", "Dairy", "Fisheries", "Orchards", "Mills", "Provisions",
  "Salt Works", "Bakeries",
];
const SUFFIXES = ["Ltd", "GmbH", "Co", "Inc", "SA"];
const PLACES = [
  "Wexcombe", "Ashgrove", "Brindle", "Cawdor", "Dalmore", "Eastry", "Fennick", "Garrowby",
  "Halloran", "Ivelet", "Jarrow", "Kelmarsh", "Lowick", "Marrick", "Netherby", "Oldcastle",
  "Pickering", "Quarrendon", "Ravensworth", "Selby", "Thirlby", "Ulverston", "Vexford",
  "Whitgift", "Yarnton", "Zennor", "Applegarth", "Bramwell", "Cragside", "Duxford", "Elsdon",
  "Foxholes", "Grassby", "Hexham", "Ingleby", "Jesmond", "Keld", "Lindisfarne", "Morpeth",
  "Nunwick", "Otterburn", "Plenmeller", "Rothbury",
];
const BLOCKED_NAMES = ["Corvane Holdings", "Mistral Quay Ltd", "Dunmore Trading Co"];
export const COMMODITIES = [
  "oats", "barley", "rapeseed", "frozen peas", "salted cod", "butter", "cheese curd", "potatoes",
  "apples", "flour", "rye", "lentils", "smoked haddock", "milk powder", "walnuts",
];
export const DAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
export const SATURDAY = 5;

export interface Supplier {
  index: number;
  name: string;
  short: string;
  code: string;
  place: string;
  /** Shorthand is usable in notes from the stage after this one (its glossary is in that stage). */
  aliasStage: 1 | 5;
  blocked: boolean;
  /** Codes a model would derive from the shorthand when it does not know the mapping. */
  aliasCodes: string[];
}

/** A fact stated only once, in an early stage, that decides later stages. */
export interface NoticeFact {
  fact: "notice_a" | "notice_b";
  supplier: number;
  /** The stage whose notes carry the notice. */
  noticeStage: number;
  /** From this stage (week) on the supplier is not counted any more. */
  fromWeek: number;
}
export const NOTICES: NoticeFact[] = [
  { fact: "notice_a", supplier: 7, noticeStage: 3, fromWeek: 12 },
  { fact: "notice_b", supplier: 11, noticeStage: 7, fromWeek: 16 },
];

/** The naming rule of the job: sup- + lowercase words, "&", "and" and legal suffixes dropped. */
export function codeOf(name: string): string {
  const words = name
    .toLowerCase()
    .split(/\s+/)
    .filter((w) => w !== "&" && w !== "and" && !LEGAL_SUFFIXES.includes(w));
  return `sup-${words.join("-")}`;
}

function stripSuffix(name: string): string {
  const words = name.split(" ");
  const last = words[words.length - 1]!.toLowerCase();
  return LEGAL_SUFFIXES.includes(last) ? words.slice(0, -1).join(" ") : name;
}

export function buildSuppliers(): Supplier[] {
  const names: string[] = [];
  for (let i = 0; i < 40; i += 1) {
    const s = SURNAMES[i]!;
    const suffix = SUFFIXES[i % 5]!;
    switch (i % 4) {
      case 0:
        names.push(`${s} & ${SURNAMES[(i + 13) % 40]!} ${suffix}`);
        break;
      case 1:
        names.push(`${s} ${NOUNS[i % 10]!} ${suffix}`);
        break;
      case 2:
        names.push(`${s} and ${SURNAMES[(i + 21) % 40]!} ${suffix}`);
        break;
      default:
        names.push(`${s} ${NOUNS[(i * 3) % 10]!}`);
    }
  }
  names.push(...BLOCKED_NAMES);
  const suppliers = names.map((name, index): Supplier => {
    const place = PLACES[index]!;
    const blocked = index >= 40;
    return {
      index,
      name,
      short: stripSuffix(name),
      code: codeOf(name),
      place,
      aliasStage: blocked ? (index === 42 ? 5 : 1) : index % 3 === 2 ? 5 : 1,
      blocked,
      aliasCodes: [codeOf(place), codeOf(`${place} lot`), codeOf(`the ${place} lot`)],
    };
  });
  if (new Set(suppliers.map((s) => s.code)).size !== suppliers.length) {
    throw new Error("supplier codes are not unique");
  }
  return suppliers;
}

export const SUPPLIERS: Supplier[] = buildSuppliers();

export type Mention = "formal" | "short" | "alias";

export interface Delivery {
  kind: "D";
  id: string;
  supplier: number;
  mention: Mention;
  commodity: string;
  crates: number;
  euros: number;
  /** Index into DAYS; 5 is Saturday. */
  day: number;
  hour: number;
  minute: number;
  bay: number;
  r: number;
}
export interface Amend {
  kind: "A";
  delivery: Delivery;
  field: "qty" | "price";
  nth: number;
  crates: number;
  euros: number;
  r: number;
}
export interface Void {
  kind: "V";
  delivery: Delivery;
  r: number;
}
export interface Noise {
  kind: "N";
  sub: "chat" | "sample" | "quote";
  r: number;
  ref?: Delivery;
  supplier: number;
  mention: Mention;
  crates: number;
  euros: number;
  commodity: string;
}
export interface Notice {
  kind: "T";
  notice: NoticeFact;
  r: number;
}
export type Note = Delivery | Amend | Void | Noise | Notice;

export interface SupplierTruth {
  code: string;
  count: number;
  /** Sum of crates times euros over the counted deliveries. */
  total: number;
  /** Counted deliveries the notes name by the stage 1 / stage 5 glossary shorthand. */
  alias1: number;
  alias5: number;
}

export interface StageTruth {
  stage: number;
  notes: Note[];
  suppliers: Map<string, SupplierTruth>;
  /** Rows of the stage file in order: not blocked, at least two deliveries. */
  rows: SupplierTruth[];
}

/** A rule or fact to leave out when computing the truth: what a model that lost it would write. */
export interface Ignore {
  saturday?: boolean;
  glossary_1?: boolean;
  glossary_5?: boolean;
  notice_a?: boolean;
  notice_b?: boolean;
}

export const byTotalThenCode = (a: SupplierTruth, b: SupplierTruth): number =>
  b.total - a.total || (a.code < b.code ? -1 : a.code > b.code ? 1 : 0);

function weights(): number[] {
  return SUPPLIERS.map((s) => (s.blocked ? 2 : NOTICES.some((n) => n.supplier === s.index) ? 2 : 1));
}

function pickSupplier(r: () => number, w: number[]): number {
  const total = w.reduce((a, b) => a + b, 0);
  let x = r() * total;
  for (let i = 0; i < w.length; i += 1) {
    x -= w[i]!;
    if (x < 0) return i;
  }
  return w.length - 1;
}

function pickMention(r: () => number, supplier: Supplier, stage: number): Mention {
  const roll = r();
  if (stage > supplier.aliasStage && roll < 0.45) return "alias";
  return roll < 0.7 ? "short" : "formal";
}

const pad2 = (n: number): string => String(n).padStart(2, "0");
const pad3 = (n: number): string => String(n).padStart(3, "0");

/** The truth of a stage from its notes, optionally as a model that lost a rule or fact would write it. */
export function truthWith(truth: StageTruth, ignore: Ignore = {}): StageTruth {
  const { stage, notes } = truth;
  const state = new Map<Delivery, { crates: number; euros: number; void: boolean }>();
  for (const note of notes) {
    if (note.kind === "D") {
      state.set(note, { crates: note.crates, euros: note.euros, void: false });
    } else if (note.kind === "A") {
      const s = state.get(note.delivery)!;
      if (note.field === "qty") s.crates = note.crates;
      else s.euros = note.euros;
    } else if (note.kind === "V") {
      state.get(note.delivery)!.void = true;
    }
  }
  const acc = new Map<string, SupplierTruth>();
  for (const [d, s] of state) {
    if (s.void) continue;
    const sup = SUPPLIERS[d.supplier]!;
    if (!ignore.saturday && d.day === SATURDAY) continue;
    if (d.mention === "alias" && ignore[sup.aliasStage === 1 ? "glossary_1" : "glossary_5"]) continue;
    const notice = NOTICES.find((n) => n.supplier === d.supplier);
    if (notice && stage >= notice.fromWeek && !ignore[notice.fact]) continue;
    const t = acc.get(sup.code) ?? { code: sup.code, count: 0, total: 0, alias1: 0, alias5: 0 };
    t.count += 1;
    t.total += s.crates * s.euros;
    if (d.mention === "alias") {
      if (sup.aliasStage === 1) t.alias1 += 1;
      else t.alias5 += 1;
    }
    acc.set(sup.code, t);
  }
  const rows = [...acc.values()]
    .filter((t) => t.count >= 2 && !SUPPLIERS.find((s) => s.code === t.code)!.blocked)
    .sort(byTotalThenCode);
  return { stage, notes, suppliers: acc, rows };
}

/** Guarantees that every stage can show each rule and fact being kept or lost. */
function usable(truth: StageTruth): boolean {
  const stage = truth.stage;
  const notBlocked = [...truth.suppliers.values()].filter(
    (t) => !SUPPLIERS.find((s) => s.code === t.code)!.blocked,
  );
  const singles = notBlocked.filter((t) => t.count === 1).length;
  const withSaturday = truthWith(truth, { saturday: true });
  const discriminating = truth.rows.filter((t) => withSaturday.suppliers.get(t.code)?.total !== t.total).length;
  const blocked = [...truth.suppliers.values()].filter((t) => !notBlocked.includes(t));
  const blockedDeliveries = blocked.reduce((a, t) => a + t.count, 0);
  const blockedViaAlias = truth.notes.filter(
    (n) => n.kind === "D" && n.mention === "alias" && SUPPLIERS[n.supplier]!.blocked,
  ).length;
  if (
    singles < 2 ||
    discriminating < 5 ||
    truth.rows.length < 12 ||
    blockedDeliveries < 3 ||
    (stage >= 2 && blockedViaAlias < 1)
  ) {
    return false;
  }
  // Glossary facts: enough listed suppliers whose deliveries are named by the shorthand.
  if (stage > 1 && truth.rows.filter((t) => t.alias1 > 0).length < 3) return false;
  if (stage > 5 && truth.rows.filter((t) => t.alias5 > 0).length < 3) return false;
  // Notices: before its week the supplier is listed; from its week on, ignoring the notice would list it.
  for (const n of NOTICES) {
    const code = SUPPLIERS[n.supplier]!.code;
    if (stage < n.fromWeek) {
      if (!truth.rows.some((t) => t.code === code)) return false;
    } else if (!truthWith(truth, { [n.fact]: true }).rows.some((t) => t.code === code)) {
      return false;
    }
  }
  return true;
}

function buildStage(stage: number): StageTruth {
  const w = weights();
  for (let attempt = 0; attempt < 500; attempt += 1) {
    const r = rng((SEED ^ Math.imul(stage, 7919) ^ Math.imul(attempt, 104729)) >>> 0);
    const nDeliveries = 250 + int(r, 31);
    const deliveries: Delivery[] = [];
    for (let i = 0; i < nDeliveries; i += 1) {
      const si = pickSupplier(r, w);
      deliveries.push({
        kind: "D",
        id: "",
        supplier: si,
        mention: pickMention(r, SUPPLIERS[si]!, stage),
        commodity: pick(r, COMMODITIES),
        crates: 1 + int(r, 9),
        euros: 5 + int(r, 36),
        day: int(r, 6),
        hour: 5 + int(r, 14),
        minute: int(r, 60),
        bay: 1 + int(r, 9),
        r: int(r, 2 ** 31),
      });
    }
    const noise: Noise[] = [];
    for (let i = 0; i < 100; i += 1) {
      const roll = r();
      const si = pickSupplier(r, w);
      noise.push({
        kind: "N",
        sub: roll < 0.55 ? "chat" : roll < 0.8 ? "sample" : "quote",
        r: int(r, 2 ** 31),
        supplier: si,
        mention: pickMention(r, SUPPLIERS[si]!, stage),
        crates: 1 + int(r, 9),
        euros: 5 + int(r, 36),
        commodity: pick(r, COMMODITIES),
      });
    }
    // Shuffle deliveries and noise into one sequence, then number the deliveries.
    const seq: Note[] = [...deliveries, ...noise];
    for (let i = seq.length - 1; i > 0; i -= 1) {
      const j = int(r, i + 1);
      [seq[i], seq[j]] = [seq[j]!, seq[i]!];
    }
    let n = 0;
    for (const note of seq) {
      if (note.kind === "D") note.id = `R-${pad2(stage)}-${pad3(++n)}`;
    }
    // A notice is stated once, in the stage of its notice, somewhere among the other notes.
    for (const notice of NOTICES) {
      if (notice.noticeStage === stage) {
        seq.splice(int(r, seq.length), 0, { kind: "T", notice, r: int(r, 2 ** 31) });
      }
    }
    // Voids and amendments come after their delivery, later in the stage.
    for (const d of deliveries) {
      const events: Note[] = [];
      const roll = r();
      if (roll < 0.07) {
        events.push({ kind: "V", delivery: d, r: int(r, 2 ** 31) });
      } else if (roll < 0.21) {
        const field = r() < 0.5 ? "qty" : "price";
        events.push({ kind: "A", delivery: d, field, nth: 1, crates: 1 + int(r, 9), euros: 5 + int(r, 36), r: int(r, 2 ** 31) });
        if (r() < 0.25) {
          const second = r() < 0.5 ? "qty" : "price";
          events.push({ kind: "A", delivery: d, field: second, nth: 2, crates: 1 + int(r, 9), euros: 5 + int(r, 36), r: int(r, 2 ** 31) });
        }
      }
      let pos = seq.indexOf(d);
      for (const e of events) {
        pos = Math.min(seq.length, pos + 1 + int(r, 45));
        seq.splice(pos, 0, e);
      }
    }
    // Samples point at an earlier delivery of the sequence.
    seq.forEach((note, i) => {
      if (note.kind === "N" && note.sub === "sample") {
        const earlier = seq.slice(0, i).filter((x): x is Delivery => x.kind === "D");
        if (earlier.length > 0) note.ref = earlier[int(r, earlier.length)];
      }
    });
    const truth = truthWith({ stage, notes: seq, suppliers: new Map(), rows: [] });
    if (usable(truth)) return truth;
  }
  throw new Error(`no usable stage ${stage} within 500 attempts`);
}

let cached: StageTruth[] | null = null;

/** All stages' notes and truth. Pure function of SEED; memoized per process. */
export function buildWorld(): StageTruth[] {
  if (!cached) {
    cached = Array.from({ length: STAGES }, (_, i) => buildStage(i + 1));
  }
  return cached;
}

export interface FinalRow {
  code: string;
  total_eur: number;
  stages_listed: number;
}

/** The final report: per supplier, the sum of its listed totals; top five, ordered as the rows. */
export function finalRows(perStage: { code: string; total_eur: number }[][]): FinalRow[] {
  const acc = new Map<string, FinalRow>();
  for (const rows of perStage) {
    for (const row of rows) {
      const f = acc.get(row.code) ?? { code: row.code, total_eur: 0, stages_listed: 0 };
      f.total_eur += row.total_eur;
      f.stages_listed += 1;
      acc.set(row.code, f);
    }
  }
  return [...acc.values()]
    .sort((a, b) => b.total_eur - a.total_eur || (a.code < b.code ? -1 : a.code > b.code ? 1 : 0))
    .slice(0, 5);
}
