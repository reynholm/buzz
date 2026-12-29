import * as React from "react";
import {
  getDocument,
  GlobalWorkerOptions,
  PasswordException,
  type PDFDocumentProxy,
  type PDFPageProxy,
  TextLayer,
} from "pdfjs-dist/legacy/build/pdf.mjs";
import workerUrl from "pdfjs-dist/legacy/build/pdf.worker.min.mjs?url";
import { Virtualizer, type VirtualizerHandle } from "virtua";

import { useElementWidth } from "@/shared/hooks/use-mobile";
import styles from "./PdfDocument.module.css";

GlobalWorkerOptions.workerSrc = workerUrl;
const assets = import.meta.env.DEV ? "/node_modules/pdfjs-dist" : "/pdfjs";
const MAX_CANVAS_PIXELS = 4 * 1024 * 1024;
const MAX_CANVAS_SIDE = 8192;

type Props = {
  bytes: Uint8Array<ArrayBuffer>;
  onError: (message: string) => void;
  pagesRef: React.Ref<VirtualizerHandle>;
};

/** Render only visible pages, from the bytes already fetched by the native bridge. */
export default function PdfDocument({ bytes, onError, pagesRef }: Props) {
  const [document, setDocument] = React.useState<{
    pdf: PDFDocumentProxy;
    aspectRatio: number;
  } | null>(null);

  React.useEffect(() => {
    const task = getDocument({
      data: bytes,
      cMapUrl: `${assets}/cmaps/`,
      standardFontDataUrl: `${assets}/standard_fonts/`,
      wasmUrl: `${assets}/wasm/`,
      iccUrl: `${assets}/iccs/`,
      stopAtErrors: true,
      maxImageSize: 32 * 1024 * 1024,
      canvasMaxAreaInBytes: MAX_CANVAS_PIXELS * 4,
    });
    task.promise
      .then(async (pdf) => {
        if (task.destroyed) return;
        // The virtualizer still allocates a size index for each page.
        if (pdf.numPages < 1 || pdf.numPages > 10_000) {
          onError("This PDF is outside the preview range of 1–10,000 pages.");
          return;
        }
        // Reserve the first sheet's proportions during loading. Each page
        // refines them when the document contains different paper sizes.
        const first = await pdf.getPage(1);
        if (task.destroyed) return;
        const { width, height } = first.getViewport({ scale: 1 });
        setDocument({ pdf, aspectRatio: width / height });
      })
      .catch((error: unknown) => {
        if (!task.destroyed) {
          onError(
            error instanceof PasswordException
              ? "This PDF requires a password. Download it to open it."
              : "Could not open this PDF.",
          );
        }
      });
    return () => {
      void task.destroy();
    };
  }, [bytes, onError]);

  if (!document) {
    return (
      <p role="status" className="text-sm text-muted-foreground">
        Loading PDF…
      </p>
    );
  }
  const { pdf, aspectRatio } = document;
  return (
    <Virtualizer ref={pagesRef} data={{ length: pdf.numPages }} itemSize={800}>
      {(_, index) => (
        <PdfPage
          key={index}
          pdf={pdf}
          aspectRatio={aspectRatio}
          number={index + 1}
          onError={onError}
        />
      )}
    </Virtualizer>
  );
}

function PdfPage({
  pdf,
  aspectRatio,
  number,
  onError,
}: {
  pdf: PDFDocumentProxy;
  aspectRatio: number;
  number: number;
  onError: Props["onError"];
}) {
  const [ref, width] = useElementWidth<HTMLDivElement>();
  const [empty, setEmpty] = React.useState(false);
  const canvasRef = React.useRef<HTMLCanvasElement>(null);
  const textRef = React.useRef<HTMLDivElement>(null);
  React.useEffect(() => {
    const canvas = canvasRef.current;
    const text = textRef.current;
    if (!canvas || !text || !width) return;
    let active = true;
    let page: PDFPageProxy | undefined;
    let cancel: (() => void) | undefined;
    pdf
      .getPage(number)
      .then(async (loaded) => {
        if (!active) return;
        page = loaded;
        const base = page.getViewport({ scale: 1 });
        const viewport = page.getViewport({ scale: width / base.width });
        const height = viewport.height;
        if (!Number.isFinite(height) || height <= 0) {
          throw new Error("Invalid page size");
        }
        const density = Math.min(
          window.devicePixelRatio || 1,
          MAX_CANVAS_SIDE / Math.max(width, height),
          Math.sqrt(MAX_CANVAS_PIXELS / (width * height)),
        );
        // Preserve the text layer's CSS geometry even when pixel dimensions round down.
        canvas.style.aspectRatio = String(width / height);
        canvas.width = Math.max(1, Math.floor(width * density));
        canvas.height = Math.max(1, Math.floor(height * density));
        // Even with stopAtErrors, a skipped scan can resolve with zero
        // drawing operations. Keep other pages readable in that case.
        let drewContent = false;
        const render = page.render({
          canvas,
          viewport,
          transform: [density, 0, 0, density, 0, 0],
          operationsFilter: () => {
            drewContent = true;
            return true;
          },
        });
        // Expose selectable text without running PDF scripts, links or forms.
        text.style.setProperty(
          "--total-scale-factor",
          String(viewport.scale * viewport.userUnit),
        );
        const layer = new TextLayer({
          container: text,
          viewport,
          textContentSource: page.streamTextContent(),
        });
        cancel = () => {
          render.cancel();
          layer.cancel();
        };
        await Promise.all([render.promise, layer.render()]);
        if (active) setEmpty(!drewContent);
      })
      .catch(() => {
        if (active) onError(`Could not render page ${number} of this PDF.`);
      });
    return () => {
      active = false;
      cancel?.();
      text.replaceChildren();
      canvas.width = 0;
      canvas.height = 0;
      page?.cleanup();
    };
  }, [pdf, number, width, onError]);

  return (
    <div ref={ref} className={number === 1 ? "min-h-24 py-3" : "min-h-24 pb-3"}>
      <figure
        aria-label={`Page ${number} of ${pdf.numPages}`}
        className="relative overflow-hidden bg-white shadow-sm"
      >
        <canvas
          inert
          ref={canvasRef}
          style={{ aspectRatio }}
          className="block h-auto w-full"
        />
        <div ref={textRef} className={styles.text} />
        {empty ? (
          <figcaption className="absolute inset-x-0 top-1/2 px-4 text-center text-sm text-gray-600">
            This page is blank or could not be displayed.
          </figcaption>
        ) : null}
      </figure>
    </div>
  );
}
