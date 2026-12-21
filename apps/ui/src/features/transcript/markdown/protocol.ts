import type { RenderedBlock } from "./render";

export interface MdRequest {
  id: number;
  key: string;
  text: string;
}

export interface MdReply {
  id: number;
  key: string;
  blocks: RenderedBlock[];
  error?: string;
}
