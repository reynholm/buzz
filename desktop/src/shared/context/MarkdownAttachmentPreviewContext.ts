import { createContext, useContext } from "react";

/** Document types supported by the conversation's attachment panel. */
export type AttachmentPreviewKind = "Markdown" | "PDF";

export type MarkdownPreviewAttachment = {
  href: string;
  filename: string;
  size?: number;
  preview: AttachmentPreviewKind;
};

export const MarkdownAttachmentPreviewContext = createContext<
  ((attachment: MarkdownPreviewAttachment, trigger: HTMLElement) => void) | null
>(null);

export const MarkdownAttachmentPreviewOpenContext = createContext(false);

export function useMarkdownAttachmentPreviewOpen() {
  return useContext(MarkdownAttachmentPreviewOpenContext);
}

export function useOpenMarkdownAttachmentPreview() {
  return useContext(MarkdownAttachmentPreviewContext);
}
