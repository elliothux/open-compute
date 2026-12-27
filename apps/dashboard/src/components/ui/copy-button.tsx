import { IconCheck, IconCopy } from "@tabler/icons-react";
import { useState } from "react";
import { Button, type ButtonSize, type ButtonVariant } from "./button";

export function CopyButton({
  value,
  label = "Copy",
  variant = "ghost",
  size = "icon",
  className,
}: {
  value: string;
  label?: string;
  variant?: ButtonVariant;
  size?: ButtonSize;
  className?: string;
}) {
  const [copied, setCopied] = useState(false);

  const handleCopy = () => {
    void navigator.clipboard.writeText(value).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1_600);
    });
  };

  return (
    <Button
      type="button"
      variant={variant}
      size={size}
      aria-label={copied ? "Copied" : label}
      title={copied ? "Copied" : label}
      onClick={handleCopy}
      className={className}
    >
      {copied ? (
        <IconCheck size={14} className="text-success" />
      ) : (
        <IconCopy size={14} />
      )}
      {size !== "icon" ? <span>{copied ? "Copied" : label}</span> : null}
    </Button>
  );
}
