/** A machine format: "pes", "pec", "dst", "exp", "jef", "vp3", or (read only) "zhs", "be" or "ofm". */
export type Format = string;

/** Load the engine: by default zigzag.wasm beside index.js. */
export function load(source?: string | URL | Response | ArrayBuffer | ArrayBufferView | WebAssembly.Module): Promise<Engine>;

export class Engine {
  /** Formats it reads (lower case, no dot). */
  readonly reads: Format[];
  /** Formats it writes. */
  readonly writes: Format[];
  /** ZigZag's version. */
  readonly version: string;
  /** Read a machine file; `ext` is its format ("pes", ".dst" or a file name). Throws if it can't. */
  read(bytes: Uint8Array | ArrayBuffer, ext: string): Design;
}

export interface Bounds { minX: number; minY: number; maxX: number; maxY: number }

export interface Stats {
  stitches: number;
  /** Different thread colours. */
  colors: number;
  colorChanges: number;
  trims: number;
  /** Moves to the next piece without cutting the thread. */
  jumps: number;
  widthMm: number;
  heightMm: number;
  /** Millimetres, x right, y down; null with no stitches. */
  bounds: Bounds | null;
}

export interface Thread {
  /** "#rrggbb" */
  color: string;
  /** The file gave this colour (DST and EXP give none: theirs are stand-ins). */
  given: boolean;
  stitches: number;
  trims: number;
  jumps: number;
  /** The thread as the file names it, where it does (PES 5+, VP3, ZHS). */
  file?: { brand: string; number: string; name: string };
  /** The nearest thread in Brother's and Janome's charts. */
  nearest?: {
    brother: { name: string; number: string | null };
    janome: { name: string; number: string };
  };
}

export interface Info {
  name: string;
  format: Format;
  /** What's wrong with the file itself (cut short, unknown codes…). */
  notes: string[];
  stats: Stats;
  /** One per colour block, in sewing order. */
  threads: Thread[];
}

export interface Fix {
  key: "join" | "short" | "long" | "trim" | "ties" | string;
  count: number;
  /** What was done, in a sentence. */
  said: string;
}

export interface Check {
  /** The fixed design is ready to sew: nothing left that needs the design, and it fits a common hoop. */
  ready: boolean;
  /** In a few words: "Ready to sew", "Ready to sew after 3 fixes"… */
  verdict: string;
  fixes: Fix[];
  /** What's still worth fixing, which needs the original design. */
  remaining: string[];
  notes: string[];
  before: Stats;
  after: Stats;
  /** The smallest common hoop it fits, mm [width, height]. */
  hoopMm: [number, number] | null;
  /** Machines with a hoop it fits. */
  machines: string[];
}

export interface Run {
  /** The thread is cut before this run (otherwise the machine jumps to it). */
  trimBefore: boolean;
  /** x, y, x, y… in millimetres. */
  points: Float32Array;
}

export interface Block {
  color: string;
  runs: Run[];
}

export class Design {
  info(): Info;
  check(): Check;
  /** A machine file: as read, or with the safe fixes made. */
  write(ext: Format, options?: { fixed?: boolean }): Uint8Array;
  stitches(options?: { fixed?: boolean }): Block[];
  /** Let go of it in the engine (also done when it's garbage collected). */
  free(): void;
  /** `using design = zz.read(…)` frees it at the end of the block. */
  [Symbol.dispose](): void;
}
