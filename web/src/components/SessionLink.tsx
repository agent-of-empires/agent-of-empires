import type { ReactNode } from "react";
import { Link, useInRouterContext } from "react-router-dom";

interface Props {
  sessionId: string;
  children?: ReactNode;
  className?: string;
  testId?: string;
}

const sessionHref = (sessionId: string) => `/session/${encodeURIComponent(sessionId)}`;

export function SessionLink({ sessionId, children, className, testId }: Props) {
  const label = children ?? sessionId.slice(0, 8);
  const cls = `underline decoration-dotted underline-offset-2 hover:text-text-primary ${className ?? ""}`;
  const routed = useInRouterContext();
  return routed ? (
    <Link to={sessionHref(sessionId)} className={cls} data-testid={testId}>
      {label}
    </Link>
  ) : (
    <a href={sessionHref(sessionId)} className={cls} data-testid={testId}>
      {label}
    </a>
  );
}
