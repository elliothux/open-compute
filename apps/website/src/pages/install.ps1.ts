import installer from "../../../../scripts/install.ps1?raw";

export const prerender = true;

export function GET(): Response {
  return new Response(installer, {
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "public, max-age=300",
    },
  });
}
