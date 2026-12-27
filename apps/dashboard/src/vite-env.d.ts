declare module "virtual:openapi-catalog" {
  export interface CompactOpenApiOperation {
    readonly id: string;
    readonly method: string;
    readonly path: string;
    readonly summary: string;
    readonly tag: string;
    readonly pathParams: readonly string[];
    readonly queryParams: readonly {
      readonly name: string;
      readonly required: boolean;
    }[];
    readonly hasBody: boolean;
    readonly contentTypes: readonly string[];
  }

  export const openApiVersion: string;
  export const openApiOperations: readonly CompactOpenApiOperation[];
}
