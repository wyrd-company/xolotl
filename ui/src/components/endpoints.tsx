import { Badge } from "@/components/ui/badge";
import { endpointName } from "@/lib/format";

/** The LLM endpoints that serve a model. */
export function Endpoints({ paths }: { paths: string[] }) {
  return (
    <div className="flex flex-wrap gap-1">
      {paths.map((e) => (
        <Badge key={e} variant="secondary" className="font-mono" title={e}>
          {endpointName(e)}
        </Badge>
      ))}
    </div>
  );
}
